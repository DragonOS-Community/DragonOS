#include <gtest/gtest.h>

#include <dirent.h>
#include <errno.h>
#include <stdlib.h>
#include <fcntl.h>
#include <linux/sched.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

#include <string>

namespace {

bool read_text_file(const char* path, std::string* out) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return false;
    }

    out->clear();
    char buf[512];
    ssize_t n = 0;
    while ((n = read(fd, buf, sizeof(buf))) > 0) {
        out->append(buf, static_cast<size_t>(n));
    }

    const int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return n >= 0;
}

bool wait_for_zombie(pid_t child) {
    siginfo_t info = {};
    int result = -1;
    do {
        result = waitid(P_PID, child, &info, WEXITED | WNOWAIT);
    } while (result < 0 && errno == EINTR);
    return result == 0 && info.si_pid == child;
}

pid_t fork_waiting_child(int* release_fd, pid_t requested = 0) {
    int pipefd[2] = {-1, -1};
    if (pipe(pipefd) != 0) {
        return -1;
    }

    struct clone_args args = {};
    args.exit_signal = SIGCHLD;
    args.set_tid = reinterpret_cast<uintptr_t>(&requested);
    args.set_tid_size = 1;
    pid_t child = requested == 0 ? fork() : syscall(SYS_clone3, &args, sizeof(args));
    if (child == 0) {
        close(pipefd[1]);
        char byte = 0;
        while (read(pipefd[0], &byte, 1) > 0) {
        }
        close(pipefd[0]);
        _exit(0);
    }

    close(pipefd[0]);
    if (child < 0) {
        close(pipefd[1]);
        return -1;
    }

    *release_fd = pipefd[1];
    return child;
}

void release_child(pid_t child, int release_fd) {
    if (release_fd >= 0) {
        close(release_fd);
    }

    int status = 0;
    while (waitpid(child, &status, 0) < 0 && errno == EINTR) {
    }
}

struct NamespaceThreadResult {
    const char* ns_name = nullptr;
    pid_t tid = -1;
    int open_errno = 0;
    bool opened = false;
    bool link_read = false;
};

void* open_thread_namespace(void* opaque) {
    auto* result = static_cast<NamespaceThreadResult*>(opaque);
    result->tid = static_cast<pid_t>(syscall(SYS_gettid));

    char path[128] = {};
    snprintf(path, sizeof(path), "/proc/%d/task/%d/ns/%s", getpid(), result->tid,
             result->ns_name);

    const int fd = open(path, O_RDONLY);
    result->open_errno = errno;
    if (fd >= 0) {
        result->opened = true;
        close(fd);
    }

    char target[128] = {};
    result->link_read = readlink(path, target, sizeof(target)) > 0;
    return nullptr;
}

bool run_namespace_thread(NamespaceThreadResult* result) {
    pthread_t thread = {};
    if (pthread_create(&thread, nullptr, open_thread_namespace, result) != 0) {
        return false;
    }
    return pthread_join(thread, nullptr) == 0;
}

void expect_reaped_directory(int dir) {
    struct stat st = {};
    EXPECT_EQ(0, fstat(dir, &st));
    for (const char* name : {"status", "cmdline"}) {
        EXPECT_EQ(-1, fstatat(dir, name, &st, 0)) << name;
        EXPECT_EQ(ESRCH, errno) << name;
    }
    const int fd = openat(dir, "status", O_RDONLY);
    EXPECT_EQ(-1, fd);
    EXPECT_EQ(ESRCH, errno);
    if (fd >= 0) {
        close(fd);
    }
    // libc readdir translates ENOENT to end of directory.
    char buf[1024];
    EXPECT_EQ(-1, syscall(SYS_getdents64, dir, buf, sizeof(buf)));
    EXPECT_EQ(ENOENT, errno);
}

}  // namespace

TEST(ProcPidReuseCache, RootListsStaticEntriesBeforeAscendingProcessIds) {
    // A lookup must not seed the directory cache with a second name for a PID.
    for (const char* alias : {"/proc/01", "/proc/+1"}) {
        struct stat st {};
        EXPECT_EQ(-1, stat(alias, &st));
        EXPECT_EQ(ENOENT, errno);
    }
    DIR* dir = opendir("/proc");
    ASSERT_NE(dir, nullptr);
    long previous = 0;
    bool saw_self = false;
    bool saw_pid = false;
    while (const auto* entry = readdir(dir)) {
        char* end = nullptr;
        const long pid = strtol(entry->d_name, &end, 10);
        if (*end) {
            EXPECT_EQ(previous, 0) << entry->d_name;
            saw_self |= strcmp(entry->d_name, "self") == 0;
        } else {
            EXPECT_GT(pid, previous);
            previous = pid;
            saw_pid |= pid == getpid();
        }
    }
    EXPECT_EQ(closedir(dir), 0);
    EXPECT_TRUE(saw_self);
    EXPECT_TRUE(saw_pid);
}

TEST(ProcPidReuseCache, DirectorySurvivesZombieButRejectsLookupAfterReap) {
    int release = -1;
    const pid_t child = fork_waiting_child(&release);
    ASSERT_GT(child, 0);
    const auto name = std::to_string(child);
    const auto path = "/proc/" + name;
    const int dir = open(path.c_str(), O_RDONLY | O_DIRECTORY);
    close(release);
    EXPECT_TRUE(wait_for_zombie(child));
    struct stat st = {};
    EXPECT_EQ(0, fstatat(dir, "status", &st, 0));
    release_child(child, -1);
    ASSERT_GE(dir, 0);
    expect_reaped_directory(dir);
    close(dir);
    EXPECT_EQ(-1, stat(path.c_str(), &st));
    EXPECT_EQ(ENOENT, errno);
    DIR* root = opendir("/proc");
    ASSERT_NE(nullptr, root);
    errno = 0;
    while (auto* entry = readdir(root)) {
        EXPECT_NE(name, entry->d_name);
    }
    EXPECT_EQ(0, errno);
    closedir(root);
}

TEST(ProcPidReuseCache, RetainedDirectoryUsesMountPidNamespace) {
    const pid_t outer = fork();
    ASSERT_GE(outer, 0);
    if (outer == 0) {
        if (unshare(CLONE_NEWNS | CLONE_NEWPID) != 0 ||
            mount(nullptr, "/", nullptr, MS_REC | MS_PRIVATE, nullptr) != 0) {
            _exit(1);
        }
        const pid_t init = fork();
        if (init == 0) {
            if (mount("proc", "/proc", "proc", 0, nullptr) != 0 || getpid() != 1) {
                _exit(2);
            }
            int release = -1;
            const pid_t child = fork_waiting_child(&release);
            if (child <= 1) {
                _exit(3);
            }
            const auto path = "/proc/" + std::to_string(child);
            const int dir = open(path.c_str(), O_RDONLY | O_DIRECTORY);
            struct stat st = {};
            EXPECT_EQ(0, fstatat(dir, "status", &st, 0));
            release_child(child, release);
            expect_reaped_directory(dir);
            close(dir);
            _exit(HasFailure() ? 4 : 0);
        }
        int status = 0;
        if (init < 0 || waitpid(init, &status, 0) != init || !WIFEXITED(status)) {
            _exit(5);
        }
        _exit(WEXITSTATUS(status));
    }
    int status = 0;
    ASSERT_EQ(outer, waitpid(outer, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(ProcPidReuseCache, NumericProcDirRefreshesAfterPidReuse) {
    int first_release = -1;
    const pid_t first = fork_waiting_child(&first_release);
    ASSERT_GT(first, 0) << "fork first child failed: errno=" << errno << " (" << strerror(errno)
                        << ")";

    char status_path[64] = {};
    snprintf(status_path, sizeof(status_path), "/proc/%d/status", first);

    std::string status;
    ASSERT_TRUE(read_text_file(status_path, &status))
        << "initial read of " << status_path << " failed: errno=" << errno << " ("
        << strerror(errno) << ")";

    const int old_dir = open(("/proc/" + std::to_string(first)).c_str(), O_RDONLY | O_DIRECTORY);
    release_child(first, first_release);
    ASSERT_GE(old_dir, 0);

    int reused_release = -1;
    // Linux cyclic allocation does not promise reuse within 128 forks.
    // Request the retired ID explicitly so this tests cache identity, not
    // a non-portable allocator timing assumption.
    const pid_t reused = fork_waiting_child(&reused_release, first);
    if (reused < 0 && (errno == EPERM || errno == ENOSYS)) {
        close(old_dir);
        GTEST_SKIP() << "deterministic PID reuse needs clone3 set_tid privilege";
    }

    ASSERT_EQ(first, reused) << "test requires PID reuse to exercise cached /proc/<pid> inode";

    expect_reaped_directory(old_dir);
    close(old_dir);
    status.clear();
    ASSERT_TRUE(read_text_file(status_path, &status))
        << "read after PID reuse should refresh stale /proc/<pid> cache: errno=" << errno << " ("
        << strerror(errno) << ")";

    char pid_line[32] = {};
    snprintf(pid_line, sizeof(pid_line), "Pid:\t%d", reused);
    EXPECT_NE(std::string::npos, status.find(pid_line)) << status_path << " content:\n" << status;

    release_child(reused, reused_release);
}

TEST(ProcPidReuseCache, ZombieFdEntriesDisappearWithEnoent) {
    int release_fd = -1;
    const pid_t child = fork_waiting_child(&release_fd);
    ASSERT_GT(child, 0);

    char fd_path[64] = {};
    snprintf(fd_path, sizeof(fd_path), "/proc/%d/fd/0", child);
    char link_target[64] = {};
    EXPECT_GE(readlink(fd_path, link_target, sizeof(link_target)), 0);

    char fdinfo_path[64] = {};
    snprintf(fdinfo_path, sizeof(fdinfo_path), "/proc/%d/fdinfo/0", child);
    const int live_fdinfo = open(fdinfo_path, O_RDONLY);
    EXPECT_GE(live_fdinfo, 0);

    const char byte = 'x';
    EXPECT_EQ(1, write(release_fd, &byte, 1));
    close(release_fd);

    const bool became_zombie = wait_for_zombie(child);
    if (became_zombie) {
        errno = 0;
        EXPECT_EQ(-1, readlink(fd_path, link_target, sizeof(link_target)));
        EXPECT_EQ(ENOENT, errno);

        errno = 0;
        const int fdinfo = open(fdinfo_path, O_RDONLY);
        EXPECT_EQ(-1, fdinfo);
        EXPECT_EQ(ENOENT, errno);
        if (fdinfo >= 0) {
            close(fdinfo);
        }

        if (live_fdinfo >= 0) {
            char byte = {};
            errno = 0;
            EXPECT_EQ(-1, read(live_fdinfo, &byte, sizeof(byte)));
            EXPECT_EQ(ENOENT, errno);
        }
    }
    if (live_fdinfo >= 0) {
        close(live_fdinfo);
    }

    int status = 0;
    pid_t waited = -1;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    EXPECT_EQ(child, waited);
    ASSERT_TRUE(became_zombie) << "child did not become observable as a zombie";
}

TEST(ProcPidReuseCache, ReusedTidRefreshesTaskNamespaceDirectory) {
    NamespaceThreadResult first;
    first.ns_name = "ipc";
    ASSERT_TRUE(run_namespace_thread(&first));
    ASSERT_GT(first.tid, 0);
    ASSERT_TRUE(first.opened)
        << "initial namespace open failed: errno=" << first.open_errno << " ("
        << strerror(first.open_errno) << ")";
    ASSERT_TRUE(first.link_read);

    constexpr int kMaxReuseAttempts = 128;
    bool observed_reuse = false;
    for (int attempt = 0; attempt < kMaxReuseAttempts; ++attempt) {
        NamespaceThreadResult replacement;
        replacement.ns_name = "uts";
        ASSERT_TRUE(run_namespace_thread(&replacement));
        ASSERT_TRUE(replacement.opened)
            << "replacement namespace open failed: tid=" << replacement.tid
            << " errno=" << replacement.open_errno << " (" << strerror(replacement.open_errno)
            << ")";
        ASSERT_TRUE(replacement.link_read);

        if (replacement.tid == first.tid) {
            observed_reuse = true;
            break;
        }
    }

    if (!observed_reuse) {
        GTEST_SKIP() << "TID reuse was not observed within the fixed attempt budget";
    }
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
