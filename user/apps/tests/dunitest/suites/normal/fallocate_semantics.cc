#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include <string>
#include <thread>

#ifndef __NR_fallocate
#if defined(__x86_64__)
#define __NR_fallocate 285
#elif defined(__riscv) || defined(__loongarch64)
#define __NR_fallocate 47
#else
#error "__NR_fallocate is not defined for this architecture"
#endif
#endif

#ifndef FALLOC_FL_KEEP_SIZE
#define FALLOC_FL_KEEP_SIZE 0x01
#endif

namespace {

long RawFallocate(int fd, int mode, off_t offset, off_t len) {
    return syscall(__NR_fallocate, fd, mode, offset, len);
}

class TempFile {
  public:
    TempFile() {
        char tmpl[] = "/tmp/dunitest_fallocate_XXXXXX";
        fd_ = mkstemp(tmpl);
        if (fd_ >= 0) {
            path_ = tmpl;
        }
    }

    ~TempFile() {
        if (fd_ >= 0) {
            close(fd_);
        }
        if (!path_.empty()) {
            unlink(path_.c_str());
        }
    }

    TempFile(const TempFile&) = delete;
    TempFile& operator=(const TempFile&) = delete;

    bool valid() const {
        return fd_ >= 0;
    }

    int fd() const {
        return fd_;
    }

    const char* path() const {
        return path_.c_str();
    }

    void unlink_path() {
        if (!path_.empty()) {
            ASSERT_EQ(0, unlink(path_.c_str())) << "unlink failed: errno=" << errno << " ("
                                                << strerror(errno) << ")";
            path_.clear();
        }
    }

    int reopen_readonly() const {
        return open(path_.c_str(), O_RDONLY);
    }

  private:
    std::string path_;
    int fd_ = -1;
};

class RamfsTempFile {
  public:
    RamfsTempFile() {
        if (mkdtemp(mountpoint_) == nullptr) {
            error_ = errno;
            return;
        }
        directory_created_ = true;
        if (mount("", mountpoint_, "ramfs", 0, nullptr) != 0) {
            error_ = errno;
            return;
        }
        mounted_ = true;
        path_ = std::string(mountpoint_) + "/file";
        fd_ = open(path_.c_str(), O_CREAT | O_RDWR | O_TRUNC, 0644);
        if (fd_ < 0) {
            error_ = errno;
        }
    }

    ~RamfsTempFile() {
        if (fd_ >= 0) {
            close(fd_);
        }
        if (!path_.empty()) {
            unlink(path_.c_str());
        }
        if (mounted_) {
            umount(mountpoint_);
        }
        if (directory_created_) {
            rmdir(mountpoint_);
        }
    }

    RamfsTempFile(const RamfsTempFile&) = delete;
    RamfsTempFile& operator=(const RamfsTempFile&) = delete;

    bool valid() const {
        return fd_ >= 0;
    }

    int fd() const {
        return fd_;
    }

    int error() const {
        return error_;
    }

  private:
    char mountpoint_[sizeof("/tmp/dunitest_fallocate_ramfs_XXXXXX")] =
        "/tmp/dunitest_fallocate_ramfs_XXXXXX";
    std::string path_;
    int fd_ = -1;
    int error_ = 0;
    bool directory_created_ = false;
    bool mounted_ = false;
};

off_t FileSize(int fd) {
    struct stat st {};
    if (fstat(fd, &st) != 0) {
        return -1;
    }
    return st.st_size;
}

bool TimespecAfter(const timespec& lhs, const timespec& rhs) {
    return lhs.tv_sec > rhs.tv_sec || (lhs.tv_sec == rhs.tv_sec && lhs.tv_nsec > rhs.tv_nsec);
}

class ScopedSignalHandler {
  public:
    explicit ScopedSignalHandler(int signal, sighandler_t handler = SIG_IGN) : signal_(signal) {
        old_handler_ = ::signal(signal_, handler);
    }

    ~ScopedSignalHandler() {
        if (old_handler_ != SIG_ERR) {
            ::signal(signal_, old_handler_);
        }
    }

  private:
    int signal_;
    sighandler_t old_handler_;
};

class ScopedRlimit {
  public:
    ScopedRlimit(int resource, rlim_t soft_limit) : resource_(resource) {
        valid_ = getrlimit(resource_, &old_) == 0;
        if (!valid_) {
            return;
        }

        struct rlimit next = old_;
        next.rlim_cur = soft_limit;
        valid_ = setrlimit(resource_, &next) == 0;
    }

    ~ScopedRlimit() {
        if (valid_) {
            setrlimit(resource_, &old_);
        }
    }

    bool valid() const {
        return valid_;
    }

  private:
    int resource_;
    struct rlimit old_ {};
    bool valid_ = false;
};

}  // namespace

TEST(FallocateSemantics, DeletedOpenFileMode0ExtendsSize) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);
    file.unlink_path();

    errno = 0;
    ASSERT_EQ(0, RawFallocate(file.fd(), 0, 0, 123)) << "fallocate failed: errno=" << errno << " ("
                                                     << strerror(errno) << ")";
    EXPECT_EQ(123, FileSize(file.fd()));
}

TEST(FallocateSemantics, Mode0DoesNotShrink) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    ASSERT_EQ(0, RawFallocate(file.fd(), 0, 0, 4096)) << "initial fallocate failed: errno=" << errno
                                                      << " (" << strerror(errno) << ")";
    ASSERT_EQ(4096, FileSize(file.fd()));

    errno = 0;
    EXPECT_EQ(0, RawFallocate(file.fd(), 0, 0, 128)) << "smaller fallocate failed: errno=" << errno
                                                     << " (" << strerror(errno) << ")";
    EXPECT_EQ(4096, FileSize(file.fd()));
}

TEST(FallocateSemantics, RamfsMode0PreservesWrittenData) {
    RamfsTempFile file;
    ASSERT_TRUE(file.valid()) << strerror(file.error());

    char contents[4096];
    for (size_t i = 0; i < sizeof(contents); ++i) {
        contents[i] = static_cast<char>(i & 0x7f);
    }
    ASSERT_EQ(static_cast<ssize_t>(sizeof(contents)),
              write(file.fd(), contents, sizeof(contents)))
        << strerror(errno);

    ASSERT_EQ(0, RawFallocate(file.fd(), 0, 0, 512)) << strerror(errno);
    EXPECT_EQ(static_cast<off_t>(sizeof(contents)), FileSize(file.fd()));

    char tail[128] = {};
    ASSERT_EQ(static_cast<ssize_t>(sizeof(tail)),
              pread(file.fd(), tail, sizeof(tail), sizeof(contents) - sizeof(tail)))
        << strerror(errno);
    EXPECT_EQ(0, memcmp(tail, contents + sizeof(contents) - sizeof(tail), sizeof(tail)));
}

TEST(FallocateSemantics, SuccessfulMode0UpdatesWriteSideMetadata) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    const timespec old_times[2] = {{1, 0}, {1, 0}};
    ASSERT_EQ(0, futimens(file.fd(), old_times)) << strerror(errno);

    struct stat before {};
    ASSERT_EQ(0, fstat(file.fd(), &before)) << strerror(errno);
    sleep(1);

    ASSERT_EQ(0, RawFallocate(file.fd(), 0, 0, 4096)) << strerror(errno);

    struct stat after {};
    ASSERT_EQ(0, fstat(file.fd(), &after)) << strerror(errno);
    EXPECT_EQ(4096, after.st_size);
    EXPECT_TRUE(TimespecAfter(after.st_mtim, before.st_mtim));
    EXPECT_TRUE(TimespecAfter(after.st_ctim, before.st_ctim));
}

TEST(FallocateSemantics, SuccessfulMode0ClearsSetidForUnprivilegedCaller) {
    if (geteuid() != 0) {
        GTEST_SKIP() << "requires root to create an unprivileged child";
    }

    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);
    ASSERT_EQ(0, fchmod(file.fd(), 06755)) << strerror(errno);

    const pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        if (setgid(1000) != 0 || setuid(1000) != 0 ||
            RawFallocate(file.fd(), 0, 0, 4096) != 0) {
            _exit(1);
        }
        _exit(0);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0)) << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));

    struct stat after {};
    ASSERT_EQ(0, fstat(file.fd(), &after)) << strerror(errno);
    EXPECT_EQ(static_cast<mode_t>(0), after.st_mode & (S_ISUID | S_ISGID));
}

TEST(FallocateSemantics, KeepSizePreservesLogicalSize) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    ASSERT_EQ(0, RawFallocate(file.fd(), FALLOC_FL_KEEP_SIZE, 0, 4096)) << strerror(errno);
    EXPECT_EQ(0, FileSize(file.fd()));
    ASSERT_EQ(1, pwrite(file.fd(), "x", 1, 0));
    EXPECT_EQ(1, FileSize(file.fd()));
}

TEST(FallocateSemantics, ReadonlyFdReturnsEbadf) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    int readonly_fd = file.reopen_readonly();
    ASSERT_GE(readonly_fd, 0) << "reopen readonly failed: " << strerror(errno);

    errno = 0;
    EXPECT_EQ(-1, RawFallocate(readonly_fd, 0, 0, 123));
    EXPECT_EQ(EBADF, errno) << "unexpected errno=" << errno << " (" << strerror(errno) << ")";

    close(readonly_fd);
}

TEST(FallocateSemantics, RlimitFsizeBlocksGrowth) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    ScopedSignalHandler ignore_sigxfsz(SIGXFSZ);
    ScopedRlimit limit(RLIMIT_FSIZE, 64);
    ASSERT_TRUE(limit.valid()) << "setrlimit failed: " << strerror(errno);

    struct stat before {};
    ASSERT_EQ(0, fstat(file.fd(), &before)) << strerror(errno);

    errno = 0;
    EXPECT_EQ(-1, RawFallocate(file.fd(), 0, 0, 128));
    EXPECT_EQ(EFBIG, errno) << "unexpected errno=" << errno << " (" << strerror(errno) << ")";

    struct stat after {};
    ASSERT_EQ(0, fstat(file.fd(), &after)) << strerror(errno);
    EXPECT_EQ(before.st_size, after.st_size);
    EXPECT_EQ(before.st_mtim.tv_sec, after.st_mtim.tv_sec);
    EXPECT_EQ(before.st_mtim.tv_nsec, after.st_mtim.tv_nsec);
    EXPECT_EQ(before.st_ctim.tv_sec, after.st_ctim.tv_sec);
    EXPECT_EQ(before.st_ctim.tv_nsec, after.st_ctim.tv_nsec);
}

namespace {

volatile sig_atomic_t truncate_limit_signals = 0;

void CountTruncateLimitSignal(int) {
    truncate_limit_signals = truncate_limit_signals + 1;
}

int CheckThreadDirectedFsize(int fd) {
    alarm(8);
    constexpr rlimit limit {64, 64};
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGXFSZ);
    if (signal(SIGXFSZ, SIG_DFL) == SIG_ERR ||
        pthread_sigmask(SIG_BLOCK, &blocked, nullptr) != 0 ||
        setrlimit(RLIMIT_FSIZE, &limit) != 0) {
        return 1;
    }

    pthread_barrier_t barrier;
    if (pthread_barrier_init(&barrier, nullptr, 2) != 0) {
        return 2;
    }
    int writer_result = 0;
    std::thread writer([&] {
        if (RawFallocate(fd, 0, 0, 128) != -1 || errno != EFBIG) {
            writer_result = 3;
        }
        pthread_barrier_wait(&barrier);
        pthread_barrier_wait(&barrier);

        // Only the writer should be able to consume the signal.
        const timespec immediate {};
        siginfo_t info {};
        if (sigtimedwait(&blocked, &info, &immediate) != SIGXFSZ && writer_result == 0) {
            writer_result = 4;
        }
        if (writer_result == 0 && (info.si_code != SI_USER || info.si_pid != getpid() ||
                                   info.si_uid != getuid())) {
            writer_result = 5;
        }
    });

    pthread_barrier_wait(&barrier);
    const timespec immediate {};
    const bool leader_has_no_signal =
        sigtimedwait(&blocked, nullptr, &immediate) == -1 && errno == EAGAIN;
    pthread_barrier_wait(&barrier);
    writer.join();
    pthread_barrier_destroy(&barrier);
    return leader_has_no_signal ? writer_result : 6;
}

int ChildExitCode(pid_t child) {
    int status;
    if (child < 0 || waitpid(child, &status, 0) != child || !WIFEXITED(status)) {
        return 7;
    }
    return WEXITSTATUS(status);
}

}  // namespace

TEST(FallocateSemantics, RlimitFsizeSignalsCallingThreadInPidNamespace) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << strerror(errno);
    const pid_t supervisor = fork();
    ASSERT_GE(supervisor, 0);
    if (supervisor == 0) {
        if (unshare(CLONE_NEWPID) != 0) {
            _exit(errno == EPERM || errno == EACCES ? 77 : 8);
        }
        const pid_t init = fork();
        if (init == 0) {
            // A namespace's PID 1 has special signal dispositions.
            const pid_t test_process = fork();
            if (test_process == 0) {
                _exit(CheckThreadDirectedFsize(file.fd()));
            }
            _exit(ChildExitCode(test_process));
        }
        _exit(ChildExitCode(init));
    }
    const int result = ChildExitCode(supervisor);
    if (result == 77) {
        GTEST_SKIP() << "PID namespace creation requires privilege";
    }
    EXPECT_EQ(0, result);
}

TEST(FallocateSemantics, RlimitFsizeOnlyConstrainsTruncateGrowth) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << strerror(errno);
    ASSERT_EQ(0, ftruncate(file.fd(), 8192));
    ASSERT_EQ(1, pwrite(file.fd(), "x", 1, 6143));

    truncate_limit_signals = 0;
    ScopedSignalHandler handler(SIGXFSZ, CountTruncateLimitSignal);
    {
        ScopedRlimit limit(RLIMIT_FSIZE, 4096);
        ASSERT_TRUE(limit.valid()) << strerror(errno);
        ASSERT_EQ(0, ftruncate(file.fd(), 7168));
        ASSERT_EQ(0, truncate(file.path(), 6144));
        ASSERT_EQ(0, truncate(file.path(), 6144));
        EXPECT_EQ(0, truncate_limit_signals);

        errno = 0;
        EXPECT_EQ(-1, ftruncate(file.fd(), 9216));
        EXPECT_EQ(EFBIG, errno);
        EXPECT_EQ(1, truncate_limit_signals);

        errno = 0;
        EXPECT_EQ(-1, truncate(file.path(), 9216));
        EXPECT_EQ(EFBIG, errno);
        EXPECT_EQ(2, truncate_limit_signals);
        EXPECT_EQ(6144, FileSize(file.fd()));
    }
    char prefix_tail = 0;
    ASSERT_EQ(1, pread(file.fd(), &prefix_tail, 1, 6143));
    EXPECT_EQ('x', prefix_tail);
    EXPECT_EQ(0, truncate(file.path(), 9216));
    EXPECT_EQ(9216, FileSize(file.fd()));
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
