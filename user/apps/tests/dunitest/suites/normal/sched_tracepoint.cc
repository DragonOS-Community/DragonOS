// sched_process_exec tracepoint 语义测试。
//
// 验证：
//   1. sched_process_exec 事件在 debugfs 下正确导出（enable/format/id 文件 + format 字段）。
//   2. enable 后执行 execve 会触发该 tracepoint，并在 trace 文件中留下记录。
//
// 对应 issue #2149。

#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <linux/capability.h>
#include <linux/perf_event.h>
#include <poll.h>
#include <pthread.h>
#include <sys/epoll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <string>
#include <vector>

namespace {

constexpr char kHelperExec[] = "--sched-tp-helper-exit0";

std::string read_to_eof(int fd, size_t chunk) {
    std::string out;
    char buf[256];
    if (chunk > sizeof(buf)) {
        chunk = sizeof(buf);
    }
    while (true) {
        const ssize_t n = read(fd, buf, chunk);
        EXPECT_GE(n, 0) << strerror(errno);
        if (n <= 0) {
            break;
        }
        out.append(buf, static_cast<size_t>(n));
    }
    return out;
}

std::string read_all(const char* path, size_t chunk = 256) {
    int fd = open(path, O_RDONLY);
    EXPECT_GE(fd, 0) << "open(" << path << ") failed: errno=" << errno << " ("
                     << strerror(errno) << ")";
    if (fd < 0) {
        return {};
    }
    std::string result = read_to_eof(fd, chunk);
    close(fd);
    return result;
}

// 向 path 写 data，返回是否写成功。
bool write_file(const char* path, const char* data) {
    int fd = open(path, O_WRONLY);
    if (fd < 0) {
        return false;
    }
    size_t len = strlen(data);
    ssize_t n = write(fd, data, len);
    close(fd);
    return n == static_cast<ssize_t>(len);
}

// mount debugfs 到 root。返回 AssertionResult，供调用处 ASSERT_TRUE 在 mount
// 失败时终止当前 TEST（Thread7：避免 void helper 里的 fatal assertion 只 return helper
// 而让测试继续对着普通目录跑、产生连锁失败）。
::testing::AssertionResult mount_debugfs(const char* root) {
    if (mount("none", root, "debugfs", 0, nullptr) != 0) {
        return ::testing::AssertionFailure()
               << "mount debugfs failed: errno=" << errno << " (" << strerror(errno)
               << ")";
    }
    return ::testing::AssertionSuccess();
}

// RAII guard：持有 debugfs mount 点，保证任意 ASSERT 提前 return 时都恢复测试前
// 状态（Thread8：否则中途 ASSERT 失败会泄漏 enabled 的 static key + mount 点，污染
// 共享 buffer 并给后续无关 exec 永久加开销）。
//
// 构造前提：mount_debugfs 已成功（mount 已生效）。此时析构必须 umount + rmdir。
// arm_enable()：在事件成功 enable 后调用，记录 enable 文件路径；析构时写回 "0"。
// 析构顺序：disable（仅当 arm 过）→ umount → rmdir。不可拷贝/移动（持有路径所有权）。
class DebugfsMount {
 public:
    explicit DebugfsMount(const char* root) : root_(root) {}

    ~DebugfsMount() {
        if (!enable_path_.empty()) {
            write_file(enable_path_.c_str(), "0");
        }
        if (mounted_) {
            umount(root_.c_str());
        }
        rmdir(root_.c_str());
    }

    DebugfsMount(const DebugfsMount&) = delete;
    DebugfsMount& operator=(const DebugfsMount&) = delete;

    // 在事件成功 enable 后调用：析构时把该文件写回 "0"。
    void arm_enable(const char* enable_path) { enable_path_ = enable_path; }
    void mark_mounted() { mounted_ = true; }

 private:
    std::string root_;
    std::string enable_path_;
    bool mounted_ = false;
};

class TemporaryPath {
 public:
    explicit TemporaryPath(const char* path) : path_(path) {}
    ~TemporaryPath() { unlink(path_.c_str()); }
    TemporaryPath(const TemporaryPath&) = delete;
    TemporaryPath& operator=(const TemporaryPath&) = delete;

 private:
    std::string path_;
};

class ScopedAffinity {
 public:
    explicit ScopedAffinity(const cpu_set_t& original) : original_(original) {}

    ~ScopedAffinity() {
        if (sched_setaffinity(0, sizeof(original_), &original_) != 0) {
            ADD_FAILURE() << "failed to restore CPU affinity: " << strerror(errno);
        }
    }

    ScopedAffinity(const ScopedAffinity&) = delete;
    ScopedAffinity& operator=(const ScopedAffinity&) = delete;

 private:
    cpu_set_t original_;
};

std::string record_for_pid(const std::string& trace, pid_t pid) {
    const std::string pid_field = " pid=" + std::to_string(pid) + " old_pid=";
    size_t start = 0;
    while (start < trace.size()) {
        size_t end = trace.find('\n', start);
        if (end == std::string::npos) end = trace.size();
        std::string line = trace.substr(start, end - start);
        if (line.find("sched_process_exec(") != std::string::npos &&
            line.find(pid_field) != std::string::npos) {
            return line;
        }
        start = end + 1;
    }
    return {};
}

[[noreturn]] void helper_exec_exit0();

bool copy_file(const char* source, const char* destination) {
    int in = open(source, O_RDONLY);
    if (in < 0) return false;
    int out = open(destination, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (out < 0) {
        close(in);
        return false;
    }
    bool ok = true;
    char buf[4096];
    while (true) {
        ssize_t n = read(in, buf, sizeof(buf));
        if (n == 0) break;
        if (n < 0) {
            ok = false;
            break;
        }
        ssize_t written = 0;
        while (written < n) {
            ssize_t part = write(out, buf + written, static_cast<size_t>(n - written));
            if (part <= 0) {
                ok = false;
                break;
            }
            written += part;
        }
        if (!ok) break;
    }
    close(in);
    close(out);
    return ok;
}

pid_t run_exec_on_cpu(int cpu) {
    pid_t child = fork();
    if (child == 0) {
        cpu_set_t set;
        CPU_ZERO(&set);
        CPU_SET(cpu, &set);
        if (sched_setaffinity(0, sizeof(set), &set) != 0) _exit(126);
        helper_exec_exit0();
    }
    return child;
}

// 子模式：被 execve 进来后立即退出 0。
[[noreturn]] void helper_exec_exit0() {
    char arg0[] = "/proc/self/exe";
    char arg1[] = "--sched-tp-helper-exit0";
    char* const argv[] = {arg0, arg1, nullptr};
    char* const envp[] = {nullptr};
    execve("/proc/self/exe", argv, envp);
    _exit(127);
}

// non-leader exec 辅助：sibling 线程（非 leader）执行 execve。
void* sibling_exec_thread(void* arg) {
    int notify_fd = *static_cast<int*>(arg);
    pid_t tid = static_cast<pid_t>(syscall(SYS_gettid));
    if (write(notify_fd, &tid, sizeof(tid)) != sizeof(tid)) {
        _exit(2);
    }
    close(notify_fd);
    helper_exec_exit0();
    return nullptr;
}

// 子模式：创建 sibling 线程（非 leader）执行 execve，主线程（leader）永久挂起。
// 触发内核 de_thread 的 raw_pid 交换路径（old_pid ≠ pid）。
[[noreturn]] void helper_sibling_exec_exit0(int notify_fd) {
    pthread_t thread;
    if (pthread_create(&thread, nullptr, sibling_exec_thread, &notify_fd) != 0) {
        _exit(1);
    }
    for (;;) {
        pause();
    }
}

}  // namespace

TEST(SchedProcessExitTp, RecordsFinalTaskNameAndPid) {
    const auto root = "/tmp/exit_trace_" + std::to_string(getpid());
    ASSERT_EQ(0, mkdir(root.c_str(), 0755));
    DebugfsMount guard(root.c_str());
    ASSERT_TRUE(mount_debugfs(root.c_str()));
    guard.mark_mounted();
    const auto trace = root + "/tracing/trace";
    const auto enable = root + "/tracing/events/sched/sched_process_exit/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    ASSERT_TRUE(write_file(enable.c_str(), "1"));
    guard.arm_enable(enable.c_str());

    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        _exit(prctl(PR_SET_NAME, "exit comm check", 0, 0, 0) == 0 ? 0 : 1);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));
    ASSERT_TRUE(write_file(enable.c_str(), "0"));

    const auto records = read_all(trace.c_str());
    const auto fields = "comm=exit comm check pid=" + std::to_string(child) + " prio=";
    EXPECT_NE(std::string::npos, records.find(fields)) << records;
}

TEST(SyscallTracepoint, SavedCmdlinesKeepsLatestNameAcrossShortReads) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/saved_comm_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755));
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();
    const std::string tracing = std::string(root) + "/tracing/";
    const std::string enable = tracing + "events/syscalls/sys_enter_openat/enable";
    ASSERT_TRUE(write_file(enable.c_str(), "1"));
    guard.arm_enable(enable.c_str());

    // Use a child so the test runner keeps its own comm.
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        for (const char* name : {"old", "new name/path"}) {
            if (prctl(PR_SET_NAME, name, 0, 0, 0) != 0) _exit(1);
            int fd = open("/dev/null", O_RDONLY);
            if (fd < 0) _exit(2);
            close(fd);
        }
        _exit(0);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));
    ASSERT_TRUE(write_file(enable.c_str(), "0"));

    const std::string path = tracing + "saved_cmdlines";
    const std::string names = read_all(path.c_str(), 1);
    EXPECT_EQ(names, read_all(path.c_str()));
    EXPECT_EQ(std::string::npos, names.find('\0'));
    const std::string pid = std::to_string(child);
    const std::string lines = "\n" + names;
    const std::string key = "\n" + pid + " ";
    const size_t pos = lines.find(key);
    ASSERT_NE(std::string::npos, pos);
    EXPECT_EQ(pos, lines.find(key + "new name/path\n"));
    EXPECT_EQ(std::string::npos, lines.find(key, pos + 1));

    const std::string trace = read_all((tracing + "trace").c_str());
    EXPECT_NE(std::string::npos, trace.find("new name/path-" + pid + " "));

    const std::string size = tracing + "saved_cmdlines_size";
    const std::string original = read_all(size.c_str());
    ASSERT_FALSE(original.empty());
    const struct {
        const char* input;
        int error;
    } invalid[] = {{"0", EINVAL}, {"32769", EINVAL}, {" 1", EINVAL},
                   {"1\n\n", EINVAL}, {"18446744073709551616", ERANGE}};
    for (const auto& entry : invalid) {
        int fd = open(size.c_str(), O_WRONLY);
        ASSERT_GE(fd, 0);
        EXPECT_EQ(-1, write(fd, entry.input, strlen(entry.input)));
        EXPECT_EQ(entry.error, errno);
        close(fd);
    }
    EXPECT_EQ(names, read_all(path.c_str()));
    EXPECT_TRUE(write_file(size.c_str(), original.c_str()));
    EXPECT_TRUE(read_all(path.c_str()).empty());
}

TEST(SyscallTracepoint, OpenatRecordsItsOwnCalls) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/openat_trace_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    const std::string trace = std::string(root) + "/tracing/trace";
    const std::string enable = std::string(root) + "/tracing/events/syscalls/sys_enter_openat/enable";
    const std::string format_path = std::string(root) + "/tracing/events/syscalls/sys_enter_openat/format";
    const std::string format = read_all(format_path.c_str());
    EXPECT_NE(std::string::npos, format.find("field: i32 __syscall_nr offset: 8; size: 4; signed: 1;"));
    EXPECT_NE(std::string::npos, format.find("field: u64 dfd offset: 16; size: 8; signed: 0;"));
    EXPECT_NE(std::string::npos, format.find("field: u64 filename offset: 24; size: 8; signed: 0;"));
    EXPECT_NE(std::string::npos, format.find("field: u64 flags offset: 32; size: 8; signed: 0;"));
    EXPECT_NE(std::string::npos, format.find("field: u64 mode offset: 40; size: 8; signed: 0;"));
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    const int control = open(enable.c_str(), O_WRONLY);
    ASSERT_GE(control, 0) << strerror(errno);
    const int dir = open("/dev", O_RDONLY | O_DIRECTORY);
    if (dir < 0) {
        close(control);
        FAIL() << "cannot open /dev: " << strerror(errno);
    }
    guard.arm_enable(enable.c_str());

    const char leaf[] = "null";
    constexpr int flags = O_RDONLY | O_CLOEXEC;
    constexpr unsigned int mode = 0640;
    EXPECT_EQ(1, write(control, "1", 1));
    long fd = syscall(SYS_openat, dir, leaf, flags, mode);
    EXPECT_GE(fd, 0) << strerror(errno);
    if (fd >= 0) close(static_cast<int>(fd));
    EXPECT_EQ(-1, syscall(SYS_openat, -1, "null", O_RDONLY, 0));
    EXPECT_EQ(EBADF, errno);
#ifdef SYS_open
    fd = syscall(SYS_open, "/dev/null", O_RDONLY, 0);
    EXPECT_GE(fd, 0) << strerror(errno);
    if (fd >= 0) close(static_cast<int>(fd));
#endif
#ifdef SYS_creat
    char legacy_path[128] = {};
    snprintf(legacy_path, sizeof(legacy_path), "/tmp/openat_trace_legacy_%d", getpid());
    TemporaryPath legacy_file(legacy_path);
    fd = syscall(SYS_creat, legacy_path, 0600);
    EXPECT_GE(fd, 0) << strerror(errno);
    if (fd >= 0) close(static_cast<int>(fd));
#endif
    EXPECT_EQ(1, write(control, "0", 1));
    fd = syscall(SYS_openat, dir, "null", O_RDONLY, 0);
    EXPECT_GE(fd, 0) << strerror(errno);
    if (fd >= 0) close(static_cast<int>(fd));
    close(dir);
    close(control);

    const std::string tid = "-" + std::to_string(syscall(SYS_gettid)) + " ";
    char expected[160] = {};
    snprintf(expected, sizeof(expected), "sys_enter_openat(dfd: %d, path: %#llx, o_flags: %d, mode: %u)",
             dir, static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(leaf)), flags, mode);
    const std::string records = read_all(trace.c_str());
    int count = 0;
    bool saw_dir = false;
    bool saw_invalid = false;
    for (size_t begin = 0; begin < records.size();) {
        const size_t end = records.find('\n', begin);
        const std::string line = records.substr(begin, end - begin);
        if (line.find(tid) != std::string::npos && line.find("sys_enter_openat(") != std::string::npos) {
            ++count;
            saw_dir |= line.find(expected) != std::string::npos;
            saw_invalid |= line.find("sys_enter_openat(dfd: -1,") != std::string::npos;
        }
        if (end == std::string::npos) break;
        begin = end + 1;
    }
    EXPECT_EQ(2, count);
    EXPECT_TRUE(saw_dir);
    EXPECT_TRUE(saw_invalid);
}

TEST(SyscallTracepoint, TextRecordsKeepSourceCpuAndTime) {
    cpu_set_t available;
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(available), &available)) << strerror(errno);
    ScopedAffinity affinity_guard(available);
    int source_cpu = -1;
    int reader_cpu = -1;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &available)) continue;
        if (source_cpu < 0) {
            source_cpu = cpu;
        } else {
            reader_cpu = cpu;
            break;
        }
    }
    ASSERT_GE(reader_cpu, 0) << "SMP acceptance requires at least two available CPUs";
    auto pin = [](int cpu) {
        cpu_set_t mask;
        CPU_ZERO(&mask);
        CPU_SET(cpu, &mask);
        return sched_setaffinity(0, sizeof(mask), &mask);
    };

    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/openat_source_trace_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();
    const std::string tracing = std::string(root) + "/tracing";
    const std::string trace = tracing + "/trace";
    const std::string enable = tracing + "/events/syscalls/sys_enter_openat/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    guard.arm_enable(enable.c_str());

    ASSERT_EQ(0, pin(source_cpu));
    ASSERT_TRUE(write_file(enable.c_str(), "1"));
    const char path[] = "/dev/null";
    timespec before[2] = {};
    timespec after[2] = {};
    for (int i = 0; i < 2; ++i) {
        if (i > 0) {
            const timespec interval = {0, 20'000'000};
            ASSERT_EQ(0, nanosleep(&interval, nullptr));
        }
        ASSERT_EQ(0, clock_gettime(CLOCK_MONOTONIC, &before[i]));
        const long fd = syscall(SYS_openat, AT_FDCWD, path, O_RDONLY, 0);
        ASSERT_GE(fd, 0) << strerror(errno);
        const int clock_result = clock_gettime(CLOCK_MONOTONIC, &after[i]);
        EXPECT_EQ(0, close(static_cast<int>(fd)));
        ASSERT_EQ(0, clock_result);
    }
    ASSERT_TRUE(write_file(enable.c_str(), "0"));
    ASSERT_EQ(0, pin(reader_cpu));

    const std::string tid = "-" + std::to_string(syscall(SYS_gettid)) + " ";
    char event[96] = {};
    snprintf(event, sizeof(event), "sys_enter_openat(dfd: %d, path: %#llx,", AT_FDCWD,
             static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(path)));
    auto matching_lines = [&](const std::string& records) {
        std::vector<std::string> lines;
        for (size_t begin = 0; begin < records.size();) {
            const size_t end = records.find('\n', begin);
            const std::string line = records.substr(begin, end - begin);
            if (line.find(tid) != std::string::npos && line.find(event) != std::string::npos) {
                lines.push_back(line);
            }
            if (end == std::string::npos) break;
            begin = end + 1;
        }
        return lines;
    };
    auto micros = [](const timespec& ts) {
        return static_cast<long long>(ts.tv_sec) * 1'000'000 + ts.tv_nsec / 1000;
    };

    const auto first = matching_lines(read_all(trace.c_str()));
    ASSERT_EQ(2u, first.size());
    for (int i = 0; i < 2; ++i) {
        const auto bracket = first[i].find('[');
        ASSERT_NE(std::string::npos, bracket) << first[i];
        int cpu = -1;
        int fractional = -1;
        long long seconds = -1;
        ASSERT_EQ(3, sscanf(first[i].c_str() + bracket, "[%d] %*s %lld.%d:",
                            &cpu, &seconds, &fractional)) << first[i];
        const long long stamp = seconds * 1'000'000 + fractional;
        EXPECT_EQ(source_cpu, cpu);
        EXPECT_GE(stamp, micros(before[i]));
        EXPECT_LE(stamp, micros(after[i]));
    }

    const timespec reader_delay = {0, 20'000'000};
    ASSERT_EQ(0, nanosleep(&reader_delay, nullptr));
    EXPECT_EQ(first, matching_lines(read_all(trace.c_str())));

    // The events above are already queued; a live trace_pipe read has no EOF.
    const int pipe = open((tracing + "/trace_pipe").c_str(), O_RDONLY);
    ASSERT_GE(pipe, 0) << strerror(errno);
    char buf[4096];
    const ssize_t size = read(pipe, buf, sizeof(buf));
    EXPECT_EQ(0, close(pipe));
    ASSERT_GT(size, 0) << strerror(errno);
    EXPECT_EQ(first, matching_lines(std::string(buf, static_cast<size_t>(size))));
}

struct Fd {
    int value;
    ~Fd() { if (value >= 0) close(value); }
};

TEST(SyscallTracepoint, TracePipePreservesPartialRecordsAcrossDup) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/trace_stream_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755));
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();
    const std::string tracing = std::string(root) + "/tracing";
    const std::string enable = tracing + "/events/syscalls/sys_enter_openat/enable";
    const std::string path = tracing + "/trace_pipe";
    guard.arm_enable(enable.c_str());
    Fd source{open(enable.c_str(), O_WRONLY)};
    Fd stream{open(path.c_str(), O_RDONLY | O_NONBLOCK)};
    Fd copy{dup(stream.value)};
    Fd other{open(path.c_str(), O_RDONLY)};
    ASSERT_GE(source.value, 0);
    ASSERT_GE(stream.value, 0);
    ASSERT_GE(copy.value, 0);
    ASSERT_GE(other.value, 0);
    ASSERT_TRUE(write_file((tracing + "/trace").c_str(), "0"));

    EXPECT_EQ(-1, lseek(stream.value, 0, SEEK_SET));
    EXPECT_EQ(ESPIPE, errno);
    pollfd pfd{stream.value, POLLIN, 0};
    ASSERT_EQ(0, poll(&pfd, 1, 0));
    char buf[7];
    ASSERT_EQ(-1, read(stream.value, buf, sizeof(buf)));
    EXPECT_EQ(EAGAIN, errno);
    ASSERT_EQ(0, fcntl(other.value, F_SETFL, O_NONBLOCK));

    Fd ep{epoll_create1(EPOLL_CLOEXEC)};
    ASSERT_GE(ep.value, 0);
    epoll_event event{};
    event.events = EPOLLIN;
    ASSERT_EQ(0, epoll_ctl(ep.value, EPOLL_CTL_ADD, stream.value, &event));
    EXPECT_EQ(0, epoll_wait(ep.value, &event, 1, 0));

    ASSERT_EQ(1, write(source.value, "1", 1));
    const int fd = syscall(SYS_openat, 12345, "/dev/null", O_RDONLY, 0);
    ASSERT_EQ(1, write(source.value, "0", 1));
    ASSERT_GE(fd, 0);
    close(fd);
    ASSERT_EQ(1, epoll_wait(ep.value, &event, 1, 2000));
    EXPECT_NE(0u, event.events & EPOLLIN);
    ASSERT_EQ(1, read(stream.value, buf, 1));
    std::string line(buf, 1);
    ASSERT_EQ(-1, read(other.value, buf, sizeof(buf)));
    EXPECT_EQ(EAGAIN, errno);
    ASSERT_EQ(1, poll(&pfd, 1, 0));
    while (line.back() != '\n') {
        const ssize_t n = read(copy.value, buf, sizeof(buf));
        ASSERT_GT(n, 0);
        line.append(buf, n);
    }
    EXPECT_NE(std::string::npos, line.find("sys_enter_openat(")) << line;
    EXPECT_EQ(0, poll(&pfd, 1, 0));
    EXPECT_EQ(0, epoll_wait(ep.value, &event, 1, 0));

    // Exercise a blocking reader without any epoll subscriber. A timeout
    // must terminate the child, not interrupt a read and mask a lost wake.
    ASSERT_EQ(0, epoll_ctl(ep.value, EPOLL_CTL_DEL, stream.value, nullptr));
    ASSERT_EQ(0, fcntl(copy.value, F_SETFL, 0));
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        alarm(5);
        _exit(read(stream.value, buf, sizeof(buf)) > 0 ? 0 : 1);
    }
    usleep(20000);
    EXPECT_EQ(1, write(source.value, "1", 1));
    Fd trigger{open("/dev/null", O_RDONLY)};
    EXPECT_EQ(1, write(source.value, "0", 1));
    EXPECT_GE(trigger.value, 0);
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST(SyscallTracepoint, OverflowKeepsNewestRecordsAndReportsLoss) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/openat_wrap_trace_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();
    const std::string tracing = std::string(root) + "/tracing";
    const std::string trace = tracing + "/trace";
    const std::string enable = tracing + "/events/syscalls/sys_enter_openat/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    guard.arm_enable(enable.c_str());
    ASSERT_TRUE(write_file(enable.c_str(), "1"));

    // An absolute path ignores dirfd. Use it as an event sequence number.
    for (int i = 0; i < 4100; ++i) {
        const long fd = syscall(SYS_openat, 10000 + i, "/dev/null", O_RDONLY, 0);
        ASSERT_GE(fd, 0);
        ASSERT_EQ(0, close(static_cast<int>(fd)));
    }
    ASSERT_TRUE(write_file(enable.c_str(), "0"));
    const auto text = read_all(trace.c_str());
    const auto header = text.find("entries-in-buffer/entries-written: ");
    ASSERT_NE(std::string::npos, header);
    size_t kept = 0, total = 0;
    ASSERT_EQ(2, sscanf(text.c_str() + header, "entries-in-buffer/entries-written: %zu/%zu",
                        &kept, &total));
    EXPECT_EQ(4096u, kept);
    EXPECT_GE(total, 4100u);
    EXPECT_EQ(std::string::npos, text.find("sys_enter_openat(dfd: 10000,"));
    const auto last = text.find("sys_enter_openat(dfd: 14099,");
    ASSERT_NE(std::string::npos, last);
    EXPECT_LT(text.find("sys_enter_openat(dfd: 14098,"), last);
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    EXPECT_NE(std::string::npos, read_all(trace.c_str()).find("entries-in-buffer/entries-written: 0/0"));
}

TEST(SyscallTracepoint, SnapshotSupportsArbitraryReadSizesAndOffsets) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/openat_snapshot_trace_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();
    const std::string tracing = std::string(root) + "/tracing";
    const std::string trace = tracing + "/trace";
    const std::string enable = tracing + "/events/syscalls/sys_enter_openat/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    guard.arm_enable(enable.c_str());
    ASSERT_TRUE(write_file(enable.c_str(), "1"));
    for (int i = 0; i < 64; ++i) {
        const long fd = syscall(SYS_openat, AT_FDCWD, "/dev/null", O_RDONLY, 0);
        ASSERT_GE(fd, 0) << strerror(errno);
        ASSERT_EQ(0, close(static_cast<int>(fd)));
    }
    ASSERT_TRUE(write_file(enable.c_str(), "0"));

    const std::string reference = read_all(trace.c_str());
    ASSERT_GT(reference.size(), 4096u);
    ASSERT_NE(std::string::npos, reference.find("sys_enter_openat("));
    for (size_t chunk : {1, 7}) {
        EXPECT_EQ(reference, read_all(trace.c_str(), chunk)) << "chunk=" << chunk;
    }

    const int fd = open(trace.c_str(), O_RDONLY | O_CLOEXEC);
    ASSERT_GE(fd, 0) << strerror(errno);
    EXPECT_TRUE(write_file(trace.c_str(), "0"));
    char sample[7] = {};
    constexpr off_t offset = 900;
    EXPECT_EQ(static_cast<ssize_t>(sizeof(sample)), pread(fd, sample, sizeof(sample), offset));
    EXPECT_EQ(reference.substr(offset, sizeof(sample)), std::string(sample, sizeof(sample)));
    EXPECT_EQ(0, lseek(fd, 0, SEEK_CUR));
    EXPECT_EQ(offset, lseek(fd, offset, SEEK_SET));
    EXPECT_EQ(reference.substr(offset), read_to_eof(fd, 7));
    EXPECT_EQ(0, lseek(fd, 0, SEEK_SET));
    EXPECT_EQ(reference, read_to_eof(fd, 256));
    EXPECT_EQ(0, close(fd));
    EXPECT_EQ(std::string::npos, read_all(trace.c_str()).find("sys_enter_openat("));
}

TEST(SyscallTracepoint, WriteFormatsFixedArgumentArray) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/write_trace_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    const std::string trace = std::string(root) + "/tracing/trace";
    const std::string enable = std::string(root) + "/tracing/events/syscalls/sys_enter_write/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    const int input = open("/dev/null", O_WRONLY);
    ASSERT_GE(input, 0) << strerror(errno);
    guard.arm_enable(enable.c_str());
    EXPECT_TRUE(write_file(enable.c_str(), "1"));
    const char payload = 'x';
    EXPECT_EQ(1, syscall(SYS_write, input, &payload, 1, 0, 0, 0));
    EXPECT_EQ(0, close(input));
    ASSERT_TRUE(write_file(enable.c_str(), "0"));

    char args[160] = {};
    snprintf(args, sizeof(args), "sys_enter_write(id: %ld, args: [%d, %llu, 1, 0, 0, 0])",
             static_cast<long>(SYS_write), input,
             static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(&payload)));
    EXPECT_NE(std::string::npos, read_all(trace.c_str()).find(args));
}

// 事件文件存在且 format 含全部字段。
TEST(SchedProcessExecTp, EventFilesExist) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_events_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);

    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));  // Thread7：mount 失败终止测试。
    guard.mark_mounted();

    const char* base_rel = "/tracing/events/sched/sched_process_exec";
    char base[256] = {};
    snprintf(base, sizeof(base), "%s%s", root, base_rel);

    struct stat st = {};
    ASSERT_EQ(0, stat(base, &st)) << "missing event dir " << base << ": " << strerror(errno);
    EXPECT_TRUE(S_ISDIR(st.st_mode));

    char file[320] = {};
    const auto check_mode = [&](const char* dir, const char* name, mode_t expected) {
        snprintf(file, sizeof(file), "%s/%s", dir, name);
        ASSERT_EQ(0, stat(file, &st)) << file << ": " << strerror(errno);
        EXPECT_EQ(0u, st.st_uid) << file;
        EXPECT_EQ(0u, st.st_gid) << file;
        EXPECT_EQ(expected, st.st_mode & 0777) << file;
    };
    check_mode(root, "tracing", 0700);
    check_mode(root, "tracing/trace", 0640);
    check_mode(root, "tracing/trace_pipe", 0440);
    check_mode(root, "tracing/saved_cmdlines", 0440);
    check_mode(root, "tracing/saved_cmdlines_size", 0640);
    check_mode(base, "enable", 0640);
    check_mode(base, "format", 0440);
    check_mode(base, "id", 0440);

    // format 文件应含事件名与全部字段。
    snprintf(file, sizeof(file), "%s/format", base);
    std::string fmt = read_all(file);
    ASSERT_FALSE(fmt.empty());
    for (const char* needle : {"sched_process_exec", "common_pid", "__data_loc char[] filename",
                               "offset:8", "i32 pid", "offset:12", "i32 old_pid",
                               "offset:16", "filename=%s pid=%d old_pid=%d"}) {
        EXPECT_NE(std::string::npos, fmt.find(needle))
            << "format missing \"" << needle << "\"\n"
            << fmt;
    }

    // enable 默认为 "0"（未启用）。
    snprintf(file, sizeof(file), "%s/enable", base);
    std::string enable = read_all(file);
    EXPECT_NE(std::string::npos, enable.find("0")) << "enable not '0' by default: " << enable;

    // id 应为非负整数（DragonOS tracepoint id 从 0 开始递增分配）。
    snprintf(file, sizeof(file), "%s/id", base);
    std::string id = read_all(file);
    EXPECT_FALSE(id.empty());
    char* end = nullptr;
    long idval = strtol(id.c_str(), &end, 10);
    // 确认整个字符串都是数字（允许尾部换行），而非仅前缀可解析。
    ASSERT_NE(end, id.c_str()) << "id not numeric: " << id;
    while (end != nullptr && (*end == '\n' || *end == '\r' || *end == ' ')) ++end;
    EXPECT_EQ(end != nullptr && *end == '\0', true) << "id has trailing garbage: " << id;
    EXPECT_GE(idval, 0) << "invalid id: " << id;
    EXPECT_EQ(std::to_string(idval) + "\n", read_all(file, 1));
    EXPECT_NE(std::string::npos, fmt.find("\nID: " + id));

    // 清理由 RAII guard 析构完成（umount + rmdir；本测例未 enable，无需 disable）。
}

class PerfTracepoint : public testing::Test {
 protected:
    std::string root = "/tmp/perf_trace_" + std::to_string(getpid());
    DebugfsMount mount{root.c_str()};
    perf_event_attr attr{};

    void SetUp() override {
        ASSERT_EQ(0, mkdir(root.c_str(), 0755));
        ASSERT_TRUE(mount_debugfs(root.c_str()));
        mount.mark_mounted();
        const auto path = root + "/tracing/events/syscalls/sys_enter_openat/id";
        const auto id = read_all(path.c_str());
        ASSERT_FALSE(id.empty());
        attr.size = sizeof(attr);
        attr.type = PERF_TYPE_TRACEPOINT;
        attr.config = strtoul(id.c_str(), nullptr, 10);
        attr.disabled = 1;
    }

    int Open(int pid, int cpu) {
        return syscall(SYS_perf_event_open, &attr, pid, cpu, -1, 0);
    }
};

TEST_F(PerfTracepoint, EnableValidatesTheWholeValue) {
    const auto path = root + "/tracing/events/sched/sched_process_exec/enable";
    mount.arm_enable(path.c_str());
    const int fd = open(path.c_str(), O_WRONLY);
    ASSERT_GE(fd, 0);
    EXPECT_EQ(-1, write(fd, "10", 2));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ("0\n", read_all(path.c_str()));
    EXPECT_EQ(4, write(fd, "+01\n", 4));
    EXPECT_EQ(-1, write(fd, "0x", 2));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, write(fd, "18446744073709551616", 20));
    EXPECT_EQ(ERANGE, errno);
    EXPECT_EQ("1\n", read_all(path.c_str()));
    close(fd);
}

TEST_F(PerfTracepoint, RejectsUnknownEventIds) {
    const auto id = attr.config;
    for (const auto config : {id | (1ULL << 32), 0xffffffffULL}) {
        attr.config = config;
        const int fd = Open(0, -1);
        const int error = errno;
        if (fd >= 0) close(fd);
        EXPECT_EQ(-1, fd);
        EXPECT_EQ(EINVAL, error);
    }
}

TEST_F(PerfTracepoint, ScopeAndCredentials) {
    const int own = Open(syscall(SYS_gettid), -1);
    ASSERT_GE(own, 0) << strerror(errno);
    close(own);
    auto open_error = [&](int pid, int cpu) {
        const int fd = Open(pid, cpu);
        if (fd < 0) return errno;
        close(fd);
        return 0;
    };
    EXPECT_EQ(EINVAL, open_error(-1, -1));
    EXPECT_EQ(ESRCH, open_error(INT32_MAX, -1));

    // Only change the effective capabilities of a disposable test child.
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        __user_cap_header_struct header{};
        header.version = _LINUX_CAPABILITY_VERSION_3;
        __user_cap_data_struct data[2]{};
        if (syscall(SYS_capget, &header, data)) _exit(1);
        for (auto& word : data) word.effective = 0;
        if (syscall(SYS_capset, &header, data)) _exit(2);
        if (open_error(0, -1) != EACCES) _exit(3);
        for (const int cap : {CAP_PERFMON, CAP_SYS_ADMIN}) {
            const unsigned mask = 1U << (cap % 32);
            if (!(data[cap / 32].permitted & mask)) continue;
            data[cap / 32].effective = mask;
            if (syscall(SYS_capset, &header, data)) _exit(4);
            int fd = Open(0, -1);
            if (fd < 0) _exit(5);
            close(fd);
            data[cap / 32].effective = 0;
        }
        _exit(0);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST_F(PerfTracepoint, PolicyChangesApplyToNewOpens) {
    struct utsname identity{};
    ASSERT_EQ(0, uname(&identity));
    if (!strstr(identity.release, "-dragonos") && !strstr(identity.version, "-dragonos") &&
        strcmp(identity.sysname, "DragonOS") != 0) {
        GTEST_SKIP() << "Only change global perf policy in a DragonOS test guest";
    }

    constexpr char policy[] = "/proc/sys/kernel/perf_event_paranoid";
    const auto saved = read_all(policy);
    ASSERT_FALSE(saved.empty());
    const auto sched_id = read_all((root + "/tracing/events/sched/sched_process_exec/id").c_str());
    ASSERT_FALSE(sched_id.empty());

    // Keep ownership of the sysctl but drop monitoring privileges in the child.
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        __user_cap_header_struct header{};
        header.version = _LINUX_CAPABILITY_VERSION_3;
        __user_cap_data_struct caps[2]{};
        if (syscall(SYS_capget, &header, caps)) _exit(1);
        for (auto& word : caps) word.effective = 0;
        if (syscall(SYS_capset, &header, caps)) _exit(2);

        if (!write_file(policy, "1\n")) _exit(3);
        const int existing = Open(0, -1);
        if (existing < 0) _exit(4);
        const int cpu = sched_getcpu();
        if (cpu < 0 || Open(-1, cpu) >= 0 || errno != EACCES) _exit(5);
        if (!write_file(policy, "0\n")) _exit(6);
        const int system = Open(-1, cpu);
        if (system < 0 || close(system)) _exit(7);

        // A scheduler event has no task-scoped syscall RAW exception.
        const auto original = attr;
        attr.config = strtoul(sched_id.c_str(), nullptr, 10);
        attr.sample_type = PERF_SAMPLE_RAW;
        if (Open(0, -1) >= 0 || errno != EPERM) _exit(8);
        if (!write_file(policy, "-1\n")) _exit(9);
        const int raw = Open(0, -1);
        if (raw < 0 || close(raw)) _exit(10);

        attr = original;
        if (!write_file(policy, "2\n")) _exit(11);
        if (Open(0, -1) >= 0 || errno != EACCES) _exit(12);
        if (ioctl(existing, PERF_EVENT_IOC_ENABLE, 0)) _exit(13);
        if (close(openat(AT_FDCWD, "/dev/null", O_RDONLY))) _exit(14);
        uint64_t count = 0;
        if (read(existing, &count, sizeof(count)) != sizeof(count) || count != 1) _exit(15);
        _exit(0);
    }

    // Restore the original value even if the child failed or was signalled.
    int status;
    pid_t reaped;
    do {
        reaped = waitpid(child, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    ASSERT_TRUE(write_file(policy, saved.c_str())) << strerror(errno);
    EXPECT_EQ(saved, read_all(policy));
    ASSERT_EQ(child, reaped);
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST_F(PerfTracepoint, NonDumpableExecRetiresTaskCounters) {
    if (atoi(read_all("/proc/sys/fs/suid_dumpable").c_str()) == 1) {
        GTEST_SKIP() << "execute-only images are configured to remain dumpable";
    }
    char path[128];
    snprintf(path, sizeof(path), "/tmp/perf-exec-%d", getpid());
    TemporaryPath cleanup(path);
    ASSERT_TRUE(copy_file("/proc/self/exe", path));
    ASSERT_EQ(0, chmod(path, 0111));

    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (setgid(65534) || setuid(65534)) _exit(1);
        attr.exclude_kernel = 1;
        const int idle = Open(0, -1);
        attr.disabled = 0;
        const int active = Open(0, -1);
        if (idle < 0 || active < 0) _exit(2);
        if (close(openat(AT_FDCWD, "/dev/null", O_RDONLY))) _exit(3);
        char mode[] = "--check-retired-counters";
        char active_fd[16], idle_fd[16];
        snprintf(active_fd, sizeof(active_fd), "%d", active);
        snprintf(idle_fd, sizeof(idle_fd), "%d", idle);
        char* const argv[] = {path, mode, active_fd, idle_fd, nullptr};
        char* const envp[] = {nullptr};
        execve(path, argv, envp);
        _exit(4);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

// A terminal event keeps its final count even if ENABLE is issued again.
int check_retired_counters(int active, int idle) {
    const int dump = prctl(PR_GET_DUMPABLE);
    if (dump != 0 && dump != 2) return 5;
    if (ioctl(active, PERF_EVENT_IOC_ENABLE, 0) || ioctl(idle, PERF_EVENT_IOC_ENABLE, 0)) return 6;
    if (close(openat(AT_FDCWD, "/dev/null", O_RDONLY))) return 7;
    uint64_t count;
    if (read(active, &count, sizeof(count)) != sizeof(count) || count != 1) return 8;
    if (read(idle, &count, sizeof(count)) != sizeof(count) || count != 0) return 9;
    return 0;
}

TEST_F(PerfTracepoint, UnprivilegedTaskCanCountItsOwnUserEntries) {
    const auto path = root + "/tracing/events/sched/sched_process_exec/id";
    const auto sched_id = read_all(path.c_str());
    ASSERT_FALSE(sched_id.empty());
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (setgid(65534) || setuid(65534)) _exit(1);
        attr.exclude_kernel = 1;
        attr.disabled = 0;
        int fd = Open(0, -1);
        if (fd < 0) _exit(2);
        int file = openat(AT_FDCWD, "/dev/null", O_RDONLY);
        if (file < 0 || close(file)) _exit(3);
        uint64_t count = 0;
        if (read(fd, &count, sizeof(count)) != sizeof(count) || count != 1) _exit(4);
        if (Open(getppid(), -1) >= 0 || errno != EACCES) _exit(5);
        attr.sample_type = PERF_SAMPLE_RAW;
        // With no sampling period, RAW still yields only a scalar syscall count.
        close(fd);
        fd = Open(0, -1);
        if (fd < 0) _exit(6);
        if (close(openat(AT_FDCWD, "/dev/null", O_RDONLY))) _exit(7);
        if (read(fd, &count, sizeof(count)) != sizeof(count) || count != 1) _exit(8);
        attr.config = strtoul(sched_id.c_str(), nullptr, 10);
        if (Open(0, -1) >= 0 || errno != EPERM) _exit(9);
        _exit(0);
    }
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST_F(PerfTracepoint, FailedExecCountsEntryAndReportsRawErrno) {
    const std::string base = root + "/tracing/events/syscalls/";
    const std::string id = read_all((base + "sys_enter_execve/id").c_str());
    ASSERT_FALSE(id.empty());
    attr.config = strtoul(id.c_str(), nullptr, 10);
    attr.exclude_kernel = 1;
    attr.disabled = 0;
    Fd entry{Open(0, -1)};
    ASSERT_GE(entry.value, 0) << strerror(errno);

    const std::string trace = root + "/tracing/trace";
    const std::string enable = base + "sys_exit_execve/enable";
    ASSERT_TRUE(write_file(trace.c_str(), "0"));
    mount.arm_enable(enable.c_str());
    ASSERT_TRUE(write_file(enable.c_str(), "1"));
    char name[] = "missing";
    char* argv[] = {name, nullptr};
    char* envp[] = {nullptr};
    ASSERT_EQ(-1, execve((root + "/missing").c_str(), argv, envp));
    EXPECT_EQ(ENOENT, errno);
    ASSERT_TRUE(write_file(enable.c_str(), "0"));

    uint64_t count = 0;
    ASSERT_EQ(static_cast<ssize_t>(sizeof(count)), read(entry.value, &count, sizeof(count)));
    EXPECT_EQ(1u, count);
    const auto event = "sys_exit_execve(id: " + std::to_string(SYS_execve) +
                       ", ret: " + std::to_string(-ENOENT) + ")";
    EXPECT_NE(std::string::npos, read_all(trace.c_str()).find(event));
}

TEST_F(PerfTracepoint, IndependentScalarCounters) {
    auto emit = [] {
        return close(syscall(SYS_openat, AT_FDCWD, "/dev/null", O_RDONLY, 0));
    };
    auto expect_count = [](int fd, uint64_t expected) {
        uint64_t value = 0;
        ASSERT_EQ(static_cast<ssize_t>(sizeof(value)), read(fd, &value, sizeof(value)))
            << strerror(errno);
        EXPECT_EQ(expected, value);
    };

    Fd first{Open(0, -1)};
    ASSERT_GE(first.value, 0) << strerror(errno);
    uint64_t short_read;
    ASSERT_EQ(-1, read(first.value, &short_read, sizeof(short_read) - 1));
    ASSERT_EQ(ENOSPC, errno);

    {
        attr.disabled = 0;
        Fd second{Open(0, -1)};
        ASSERT_GE(second.value, 0) << strerror(errno);
        ASSERT_EQ(0, emit());
        expect_count(first.value, 0);
        expect_count(second.value, 1);

        // Repeated enable must not install a second copy of the counter.
        ASSERT_EQ(0, ioctl(first.value, PERF_EVENT_IOC_ENABLE, 0));
        ASSERT_EQ(0, ioctl(first.value, PERF_EVENT_IOC_ENABLE, 0));
        ASSERT_EQ(0, emit());
        expect_count(first.value, 1);
        ASSERT_EQ(0, ioctl(first.value, PERF_EVENT_IOC_DISABLE, 0));
        ASSERT_EQ(0, emit());
        expect_count(first.value, 1);
        expect_count(second.value, 3);
        ASSERT_EQ(0, ioctl(first.value, PERF_EVENT_IOC_RESET, 0));
        expect_count(first.value, 0);
        ASSERT_EQ(0, ioctl(first.value, PERF_EVENT_IOC_ENABLE, 0));
    }

    // Closing the other active event must preserve this subscription.
    ASSERT_EQ(0, emit());
    expect_count(first.value, 1);
}

TEST_F(PerfTracepoint, CountsOnlySelectedTaskAndCpu) {
    cpu_set_t available;
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(available), &available));
    ScopedAffinity restore(available);
    auto pin = [](int cpu) {
        cpu_set_t mask;
        CPU_ZERO(&mask);
        CPU_SET(cpu, &mask);
        return sched_setaffinity(0, sizeof(mask), &mask);
    };
    const int cpu = sched_getcpu();
    ASSERT_GE(cpu, 0);
    ASSERT_EQ(0, pin(cpu));

    Fd event{Open(0, cpu)};
    ASSERT_GE(event.value, 0) << strerror(errno);

    // A private counter needs no access to the contents of the event.
    union bpf_attr create{};
    create.map_type = BPF_MAP_TYPE_ARRAY;
    create.key_size = sizeof(uint32_t);
    create.value_size = sizeof(uint64_t);
    create.max_entries = 1;
    Fd map{static_cast<int>(syscall(SYS_bpf, BPF_MAP_CREATE, &create, sizeof(create)))};
    ASSERT_GE(map.value, 0);
    const bpf_insn code[] = {
        {BPF_ST | BPF_DW | BPF_MEM, 10, 0, -8, 0},
        {BPF_LD | BPF_DW | BPF_IMM, 1, BPF_PSEUDO_MAP_FD, 0, map.value},
        {},
        {BPF_ALU64 | BPF_MOV | BPF_X, 2, 10, 0, 0},
        {BPF_ALU64 | BPF_ADD | BPF_K, 2, 0, 0, -8},
        {BPF_JMP | BPF_CALL, 0, 0, 0, BPF_FUNC_map_lookup_elem},
        {BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 3, 0},
        {BPF_LDX | BPF_DW | BPF_MEM, 1, 0, 0, 0},
        {BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, 1},
        {BPF_STX | BPF_DW | BPF_MEM, 0, 1, 0, 0},
        {BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0},
        {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
    };
    union bpf_attr load{};
    load.prog_type = BPF_PROG_TYPE_TRACEPOINT;
    load.insns = reinterpret_cast<uintptr_t>(code);
    load.insn_cnt = sizeof(code) / sizeof(code[0]);
    load.license = reinterpret_cast<uintptr_t>("GPL");
    Fd prog{static_cast<int>(syscall(SYS_bpf, BPF_PROG_LOAD, &load, sizeof(load)))};
    ASSERT_GE(prog.value, 0) << strerror(errno);
    ASSERT_EQ(0, ioctl(event.value, PERF_EVENT_IOC_SET_BPF, prog.value));
    ASSERT_EQ(0, ioctl(event.value, PERF_EVENT_IOC_ENABLE, 0));

    auto emit = [] { return close(syscall(SYS_openat, AT_FDCWD, "/dev/null", O_RDONLY, 0)); };
    ASSERT_EQ(0, emit());
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) _exit(emit() == 0 ? 0 : 1);
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    for (int other = 0; other < CPU_SETSIZE; ++other) {
        if (other == cpu || !CPU_ISSET(other, &available)) continue;
        ASSERT_EQ(0, pin(other));
        ASSERT_EQ(other, sched_getcpu());
        ASSERT_EQ(0, emit());
        break;
    }
    ASSERT_EQ(0, ioctl(event.value, PERF_EVENT_IOC_DISABLE, 0));
    uint32_t key = 0;
    uint64_t count = 0;
    union bpf_attr lookup{};
    lookup.map_fd = map.value;
    lookup.key = reinterpret_cast<uintptr_t>(&key);
    lookup.value = reinterpret_cast<uintptr_t>(&count);
    ASSERT_EQ(0, syscall(SYS_bpf, BPF_MAP_LOOKUP_ELEM, &lookup, sizeof(lookup)));
    EXPECT_EQ(1U, count);

    // A disabled tracepoint fd keeps its filter attached until final close.
    ASSERT_EQ(0, pin(cpu));
    attr.disabled = 0;
    Fd scalar{Open(0, cpu)};
    ASSERT_GE(scalar.value, 0);
    ASSERT_EQ(0, emit());
    ASSERT_EQ(static_cast<ssize_t>(sizeof(count)), read(scalar.value, &count, sizeof(count)));
    EXPECT_EQ(0U, count);
    ASSERT_EQ(0, close(event.value));
    event.value = -1;
    ASSERT_EQ(0, emit());
    ASSERT_EQ(static_cast<ssize_t>(sizeof(count)), read(scalar.value, &count, sizeof(count)));
    EXPECT_EQ(1U, count);
}

TEST(SchedProcessExecTp, PerfCloseQueuesDeferredRelease) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_perf_close_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    char id_path[320] = {};
    char enable_path[320] = {};
    snprintf(id_path, sizeof(id_path),
             "%s/tracing/events/sched/sched_process_exec/id", root);
    snprintf(enable_path, sizeof(enable_path),
             "%s/tracing/events/sched/sched_process_exec/enable", root);
    const long id = strtol(read_all(id_path).c_str(), nullptr, 10);
    ASSERT_GE(id, 0);

    for (int iteration = 0; iteration < 32; ++iteration) {
        perf_event_attr attr {};
        attr.type = PERF_TYPE_TRACEPOINT;
        attr.size = sizeof(attr);
        attr.config = static_cast<uint64_t>(id);
        int fd = static_cast<int>(syscall(SYS_perf_event_open, &attr, -1, 0, -1, 0));
        ASSERT_GE(fd, 0) << strerror(errno);
        ASSERT_EQ(0, ioctl(fd, PERF_EVENT_IOC_ENABLE, 0)) << strerror(errno);
        EXPECT_NE(std::string::npos, read_all(enable_path).find("0"))
            << "tracefs ownership must remain independent of perf ownership";
        ASSERT_EQ(0, close(fd));
    }
    // This is an enqueue/non-blocking smoke test. Worker completion is an
    // internal lifetime invariant; this user-visible test does not pretend a
    // fixed sleep can prove that the asynchronous queue has drained.
    ASSERT_TRUE(write_file(enable_path, "1"));
    ASSERT_TRUE(write_file(enable_path, "0"));
}

// enable 后 execve 应触发事件，trace 文件留下记录。
TEST(SchedProcessExecTp, FiresOnExecve) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_fire_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);

    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));  // Thread7：mount 失败终止测试。
    guard.mark_mounted();

    const char* base_rel = "/tracing/events/sched/sched_process_exec";
    char base[256] = {};
    snprintf(base, sizeof(base), "%s%s", root, base_rel);

    // 启用事件。
    char enable_path[320] = {};
    snprintf(enable_path, sizeof(enable_path), "%s/enable", base);
    ASSERT_TRUE(write_file(enable_path, "1")) << "enable write failed";
    guard.arm_enable(enable_path);  // Thread8：任意提前 return 析构都会写回 "0"。

    // 清空 ring buffer：向 trace 写任意字节触发 clear。
    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);
    ASSERT_TRUE(write_file(trace_path, "1")) << "trace clear write failed";

    // fork + execve 自身触发 sched_process_exec。
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: " << strerror(errno);
    if (child == 0) {
        helper_exec_exit0();
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0)) << "waitpid failed: " << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "helper exit code != 0";

    // 读 trace 快照，断言含 sched_process_exec 记录。
    std::string trace = read_all(trace_path);
    ASSERT_FALSE(trace.empty()) << "trace empty after execve";
    std::string record = record_for_pid(trace, child);
    ASSERT_FALSE(record.empty()) << "no sched_process_exec record for child:\n" << trace;
    EXPECT_NE(std::string::npos, record.find("filename=/proc/self/exe")) << record;
    EXPECT_EQ(std::string::npos, record.find("comm=")) << record;

    // 清理由 RAII guard 析构完成（disable + umount + rmdir）。
}

TEST(SchedProcessExecTp, ShebangReportsOriginalScriptFilename) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_shebang_mount_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    char base[256] = {};
    snprintf(base, sizeof(base), "%s/tracing/events/sched/sched_process_exec", root);
    char enable_path[320] = {};
    snprintf(enable_path, sizeof(enable_path), "%s/enable", base);
    ASSERT_TRUE(write_file(enable_path, "1"));
    guard.arm_enable(enable_path);
    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);
    ASSERT_TRUE(write_file(trace_path, "1"));

    char script_path[160] = {};
    snprintf(script_path, sizeof(script_path), "/tmp/sched_tp_script_%d", getpid());
    TemporaryPath script_cleanup(script_path);
    int script = open(script_path, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    ASSERT_GE(script, 0) << strerror(errno);
    // Use this test binary as the interpreter. The optional shebang argument
    // switches main() into the immediate-exit helper, so the test exercises
    // shebang rewriting without depending on an unrelated shell implementation.
    const char script_body[] = "#!/proc/self/exe --sched-tp-helper-exit0\n";
    ASSERT_EQ(static_cast<ssize_t>(sizeof(script_body) - 1),
              write(script, script_body, sizeof(script_body) - 1));
    close(script);
    ASSERT_EQ(0, chmod(script_path, 0755));

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        char* const argv[] = {script_path, nullptr};
        char* const envp[] = {nullptr};
        execve(script_path, argv, envp);
        _exit(127);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));

    std::string trace = read_all(trace_path);
    std::string record = record_for_pid(trace, child);
    ASSERT_FALSE(record.empty()) << trace;
    EXPECT_NE(std::string::npos, record.find("filename=" + std::string(script_path))) << record;
    EXPECT_EQ(std::string::npos, record.find("filename=/proc/self/exe")) << record;
}

TEST(SchedProcessExecTp, LongUnicodeExecNameDoesNotCorruptCmdlineCache) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_unicode_mount_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    char base[256] = {};
    snprintf(base, sizeof(base), "%s/tracing/events/sched/sched_process_exec", root);
    char enable_path[320] = {};
    snprintf(enable_path, sizeof(enable_path), "%s/enable", base);
    ASSERT_TRUE(write_file(enable_path, "1"));
    guard.arm_enable(enable_path);
    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);
    ASSERT_TRUE(write_file(trace_path, "1"));

    // Fourteen ASCII bytes place the following three-byte UTF-8 character
    // across the old arbitrary 16-byte cache truncation boundary.
    char executable_path[192] = {};
    snprintf(executable_path, sizeof(executable_path), "/tmp/abcdefghijklmn界_exec_%d", getpid());
    TemporaryPath executable_cleanup(executable_path);
    ASSERT_TRUE(copy_file("/proc/self/exe", executable_path)) << strerror(errno);
    ASSERT_EQ(0, chmod(executable_path, 0755));

    pid_t child = fork();
    ASSERT_GE(child, 0) << strerror(errno);
    if (child == 0) {
        char arg1[] = "--sched-tp-helper-exit0";
        char* const argv[] = {executable_path, arg1, nullptr};
        char* const envp[] = {nullptr};
        execve(executable_path, argv, envp);
        _exit(127);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));

    // Reading trace exercises TraceCmdLineCache::get(), the former panic site.
    std::string trace = read_all(trace_path);
    std::string record = record_for_pid(trace, child);
    ASSERT_FALSE(record.empty()) << trace;
    EXPECT_NE(std::string::npos, record.find("filename=" + std::string(executable_path))) << record;
}

// 默认 disabled 时 execve 不应在 trace 留下 sched_process_exec 记录。
// 验证 static-key 门控：未 enable 时 tracepoint 零记录（若门控坏了永远触发，此处可抓住）。
TEST(SchedProcessExecTp, DefaultDisabledNoRecords) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_disabled_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);

    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));  // Thread7：mount 失败终止测试。
    guard.mark_mounted();

    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);

    // 清空 ring buffer。
    ASSERT_TRUE(write_file(trace_path, "1")) << "trace clear write failed";

    // 不 enable（保持默认 disabled 状态），fork + execve 自身触发。
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: " << strerror(errno);
    if (child == 0) {
        helper_exec_exit0();
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0)) << "waitpid failed: " << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "helper exit code != 0";

    // 默认 disabled：trace 中不应出现 sched_process_exec 记录。
    std::string trace = read_all(trace_path);
    EXPECT_EQ(std::string::npos, trace.find("sched_process_exec("))
        << "tracepoint fired while disabled (static-key gate broken):\n"
        << trace;

    // 清理由 RAII guard 析构完成（umount + rmdir；本测例未 enable，无需 disable）。
}

// enable 后能触发，disable 后不再触发。验证 enable/disable 状态机真正翻转 static-key。
TEST(SchedProcessExecTp, DisableStopsFiring) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_disable_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);

    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));  // Thread7：mount 失败终止测试。
    guard.mark_mounted();

    const char* base_rel = "/tracing/events/sched/sched_process_exec";
    char base[256] = {};
    snprintf(base, sizeof(base), "%s%s", root, base_rel);

    char enable_path[320] = {};
    snprintf(enable_path, sizeof(enable_path), "%s/enable", base);
    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);

    // 基线：enable 后触发。
    ASSERT_TRUE(write_file(enable_path, "1")) << "enable write failed";
    ASSERT_TRUE(write_file(enable_path, "1")) << "repeated enable write failed";
    guard.arm_enable(enable_path);  // Thread8：任意提前 return 析构都会写回 "0"。
    ASSERT_TRUE(write_file(trace_path, "1")) << "trace clear write failed";
    {
        pid_t child = fork();
        ASSERT_GE(child, 0) << "fork failed: " << strerror(errno);
        if (child == 0) {
            helper_exec_exit0();
        }
        int status = 0;
        ASSERT_EQ(child, waitpid(child, &status, 0)) << "waitpid failed: " << strerror(errno);
        ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
        ASSERT_EQ(0, WEXITSTATUS(status)) << "helper exit code != 0";
    }
    {
        std::string trace = read_all(trace_path);
        ASSERT_FALSE(trace.empty()) << "trace empty after enabled execve";
        ASSERT_NE(std::string::npos, trace.find("sched_process_exec("))
            << "enabled state did not fire (baseline):\n"
            << trace;
    }

    // disable 后清 buffer 再触发：不应再记录。
    ASSERT_TRUE(write_file(enable_path, "0")) << "disable write failed";
    ASSERT_TRUE(write_file(enable_path, "0")) << "repeated disable write failed";
    ASSERT_TRUE(write_file(trace_path, "1")) << "trace clear write failed";
    {
        pid_t child = fork();
        ASSERT_GE(child, 0) << "fork failed: " << strerror(errno);
        if (child == 0) {
            helper_exec_exit0();
        }
        int status = 0;
        ASSERT_EQ(child, waitpid(child, &status, 0)) << "waitpid failed: " << strerror(errno);
        ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
        ASSERT_EQ(0, WEXITSTATUS(status)) << "helper exit code != 0";
    }
    {
        std::string trace = read_all(trace_path);
        EXPECT_EQ(std::string::npos, trace.find("sched_process_exec("))
            << "tracepoint still fired after disable:\n"
            << trace;
    }

    // 清理由 RAII guard 析构完成（disable + umount + rmdir；析构再次写 "0" 对已 disable 状态幂等）。
}

// The control thread and executing task run on different online CPUs. This
// validates tracefs behavior in stable epochs; the kernel static-key selftest
// separately observes the raw branch on a pinned remote CPU without the
// trace_pipe_enabled secondary gate. Fewer than two available CPUs is an unmet
// SMP test environment.
TEST(SchedProcessExecTp, SmpToggleHasStableEpochs) {
    cpu_set_t available;
    CPU_ZERO(&available);
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(available), &available)) << strerror(errno);
    ScopedAffinity affinity_guard(available);
    int control_cpu = -1;
    int worker_cpu = -1;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &available)) continue;
        if (control_cpu < 0) control_cpu = cpu;
        else {
            worker_cpu = cpu;
            break;
        }
    }
    ASSERT_GE(worker_cpu, 0) << "SMP acceptance requires at least two available CPUs";
    cpu_set_t control_set;
    CPU_ZERO(&control_set);
    CPU_SET(control_cpu, &control_set);
    ASSERT_EQ(0, sched_setaffinity(0, sizeof(control_set), &control_set)) << strerror(errno);

    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_smp_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);
    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));
    guard.mark_mounted();

    char enable_path[320] = {};
    char trace_path[256] = {};
    snprintf(enable_path, sizeof(enable_path),
             "%s/tracing/events/sched/sched_process_exec/enable", root);
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);
    guard.arm_enable(enable_path);

    for (int epoch = 0; epoch < 16; ++epoch) {
        ASSERT_TRUE(write_file(enable_path, "1"));
        ASSERT_TRUE(write_file(trace_path, "1"));
        pid_t enabled_child = run_exec_on_cpu(worker_cpu);
        ASSERT_GT(enabled_child, 0);
        int status = 0;
        ASSERT_EQ(enabled_child, waitpid(enabled_child, &status, 0));
        ASSERT_TRUE(WIFEXITED(status));
        ASSERT_EQ(0, WEXITSTATUS(status));
        ASSERT_FALSE(record_for_pid(read_all(trace_path), enabled_child).empty())
            << "remote CPU missed enabled epoch " << epoch;

        ASSERT_TRUE(write_file(enable_path, "0"));
        ASSERT_TRUE(write_file(trace_path, "1"));
        pid_t disabled_child = run_exec_on_cpu(worker_cpu);
        ASSERT_GT(disabled_child, 0);
        status = 0;
        ASSERT_EQ(disabled_child, waitpid(disabled_child, &status, 0));
        ASSERT_TRUE(WIFEXITED(status));
        ASSERT_EQ(0, WEXITSTATUS(status));
        EXPECT_TRUE(record_for_pid(read_all(trace_path), disabled_child).empty())
            << "remote CPU observed stale enabled branch in epoch " << epoch;
    }
}

// non-leader 线程 execve：触发 de_thread 的 raw_pid 交换，old_pid ≠ pid。
// FiresOnExecve 走单线程 leader exec（old_pid == pid），此处覆盖非 leader 路径。
TEST(SchedProcessExecTp, NonLeaderExecFiresWithDistinctOldPid) {
    char root[128] = {};
    snprintf(root, sizeof(root), "/tmp/sched_tp_nonleader_%d", getpid());
    ASSERT_EQ(0, mkdir(root, 0755)) << strerror(errno);

    DebugfsMount guard(root);
    ASSERT_TRUE(mount_debugfs(root));  // Thread7：mount 失败终止测试。
    guard.mark_mounted();

    const char* base_rel = "/tracing/events/sched/sched_process_exec";
    char base[256] = {};
    snprintf(base, sizeof(base), "%s%s", root, base_rel);

    char enable_path[320] = {};
    snprintf(enable_path, sizeof(enable_path), "%s/enable", base);
    char trace_path[256] = {};
    snprintf(trace_path, sizeof(trace_path), "%s/tracing/trace", root);

    ASSERT_TRUE(write_file(enable_path, "1")) << "enable write failed";
    guard.arm_enable(enable_path);  // Thread8：任意提前 return 析构都会写回 "0"。
    ASSERT_TRUE(write_file(trace_path, "1")) << "trace clear write failed";

    int tid_pipe[2] = {-1, -1};
    ASSERT_EQ(0, pipe(tid_pipe)) << "pipe failed: " << strerror(errno);

    // fork child：child 创建 sibling 线程（非 leader）执行 execve，leader 永久挂起。
    pid_t child = fork();
    ASSERT_GE(child, 0) << "fork failed: " << strerror(errno);
    if (child == 0) {
        close(tid_pipe[0]);
        helper_sibling_exec_exit0(tid_pipe[1]);
    }
    close(tid_pipe[1]);
    pid_t sibling_tid = -1;
    ASSERT_EQ(static_cast<ssize_t>(sizeof(sibling_tid)),
              read(tid_pipe[0], &sibling_tid, sizeof(sibling_tid)))
        << "failed to receive sibling tid";
    close(tid_pipe[0]);

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0)) << "waitpid failed: " << strerror(errno);
    ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "helper exit code != 0";

    std::string trace = read_all(trace_path);
    ASSERT_FALSE(trace.empty()) << "trace empty after non-leader execve";

    std::string record = record_for_pid(trace, child);
    ASSERT_FALSE(record.empty())
        << "no sched_process_exec record for non-leader child:\n"
        << trace;

    // 解析 old_pid=N。注意 "old_pid=" 含 "pid=" 子串，先取 old_pid。
    size_t old_pos = record.find("old_pid=");
    ASSERT_NE(std::string::npos, old_pos) << "record missing old_pid=:\n" << record;
    long old_pid_val = strtol(record.c_str() + old_pos + strlen("old_pid="), nullptr, 10);

    // 解析 pid=N：用 " pid="（带前导空格）避免命中 old_pid 内的 pid。
    size_t pid_pos = record.find(" pid=");
    ASSERT_NE(std::string::npos, pid_pos) << "record missing pid=:\n" << record;
    long pid_val = strtol(record.c_str() + pid_pos + strlen(" pid="), nullptr, 10);

    // non-leader exec 触发 de_thread 交换：old_pid（调用 execve 线程原 PID）≠ pid（交换后 leader PID）。
    EXPECT_EQ(child, pid_val) << record;
    EXPECT_EQ(sibling_tid, old_pid_val) << record;

    // 清理由 RAII guard 析构完成（disable + umount + rmdir）。
}

int main(int argc, char** argv) {
    if (argc == 4 && strcmp(argv[1], "--check-retired-counters") == 0) {
        _exit(check_retired_counters(atoi(argv[2]), atoi(argv[3])));
    }
    // 子模式：被 execve 进来后立即退出 0。
    if (argc >= 2 && strcmp(argv[1], kHelperExec) == 0) {
        _exit(0);
    }
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
