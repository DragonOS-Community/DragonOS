#include <gtest/gtest.h>

#include <atomic>
#include <climits>
#include <cstdio>
#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include <time.h>
#include <thread>
#include <vector>

namespace {

int FirstCpu(const cpu_set_t& set) {
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (CPU_ISSET(cpu, &set)) {
            return cpu;
        }
    }
    return -1;
}

int NextCpu(const cpu_set_t& set, int after) {
    for (int cpu = after + 1; cpu < CPU_SETSIZE; ++cpu) {
        if (CPU_ISSET(cpu, &set)) {
            return cpu;
        }
    }
    return -1;
}

std::string CpuSetToString(const cpu_set_t& set) {
    std::string out = "{";
    bool first = true;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &set)) {
            continue;
        }
        if (!first) {
            out += ",";
        }
        first = false;
        out += std::to_string(cpu);
    }
    out += "}";
    return out;
}

void ExpectCpuSetEq(const cpu_set_t& expected, const cpu_set_t& actual) {
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        EXPECT_EQ(CPU_ISSET(cpu, &expected), CPU_ISSET(cpu, &actual))
            << "cpu=" << cpu << " expected=" << CpuSetToString(expected)
            << " actual=" << CpuSetToString(actual);
    }
}

int SetOneCpu(pid_t tid, int cpu) {
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    return sched_setaffinity(tid, sizeof(set), &set);
}

int CurrentCpu() {
    unsigned int cpu = 0;
    if (syscall(SYS_getcpu, &cpu, nullptr, nullptr) != 0) {
        return -1;
    }
    return static_cast<int>(cpu);
}

bool WaitUntil(const std::atomic<int>& value, int expected, int rounds) {
    for (int i = 0; i < rounds; ++i) {
        if (value.load(std::memory_order_acquire) == expected) {
            return true;
        }
        sched_yield();
    }
    return false;
}

class SchedAffinityFixture : public ::testing::Test {
protected:
    void SetUp() override {
        CPU_ZERO(&original_);
        ASSERT_EQ(0, sched_getaffinity(0, sizeof(original_), &original_))
            << "sched_getaffinity failed: errno=" << errno << " (" << strerror(errno) << ")";
        ASSERT_GE(FirstCpu(original_), 0) << "initial affinity is empty";
    }

    void TearDown() override {
        if (sched_setaffinity(0, sizeof(original_), &original_) != 0) {
            ADD_FAILURE() << "restore sched_setaffinity failed: errno=" << errno << " ("
                          << strerror(errno) << ")";
        }
    }

    cpu_set_t SingleCpuMask(int cpu) const {
        cpu_set_t set;
        CPU_ZERO(&set);
        CPU_SET(cpu, &set);
        return set;
    }

    cpu_set_t original_ {};
};

struct BusyWorkerState {
    std::atomic<int> ready {0};
    std::atomic<int> done {0};
    std::atomic<int> seen_dst {0};
    std::atomic<int> tid {0};
    std::atomic<int> last_cpu {-1};
    std::atomic<int> setup_errno {0};
    int src_cpu = -1;
    int dst_cpu = -1;
};

void* BusyWorker(void* arg) {
    auto* state = static_cast<BusyWorkerState*>(arg);
    state->tid.store(static_cast<int>(syscall(SYS_gettid)), std::memory_order_release);

    if (SetOneCpu(0, state->src_cpu) != 0) {
        state->setup_errno.store(errno, std::memory_order_release);
        state->done.store(1, std::memory_order_release);
        return reinterpret_cast<void*>(1);
    }

    state->ready.store(1, std::memory_order_release);
    while (state->done.load(std::memory_order_acquire) == 0) {
        const int cpu = CurrentCpu();
        state->last_cpu.store(cpu, std::memory_order_release);
        if (cpu == state->dst_cpu) {
            state->seen_dst.store(1, std::memory_order_release);
        }
    }

    return nullptr;
}

}  // namespace

TEST_F(SchedAffinityFixture, SetGetRoundTripSingleCpu) {
    const int cpu = FirstCpu(original_);
    ASSERT_GE(cpu, 0);

    cpu_set_t target = SingleCpuMask(cpu);
    ASSERT_EQ(0, sched_setaffinity(0, sizeof(target), &target))
        << "sched_setaffinity failed: errno=" << errno << " (" << strerror(errno) << ")";

    cpu_set_t current;
    CPU_ZERO(&current);
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(current), &current))
        << "sched_getaffinity failed: errno=" << errno << " (" << strerror(errno) << ")";

    ExpectCpuSetEq(target, current);
}

TEST_F(SchedAffinityFixture, ForkChildInheritsAffinity) {
    const int cpu = FirstCpu(original_);
    ASSERT_GE(cpu, 0);

    cpu_set_t target = SingleCpuMask(cpu);
    ASSERT_EQ(0, sched_setaffinity(0, sizeof(target), &target))
        << "sched_setaffinity failed: errno=" << errno << " (" << strerror(errno) << ")";

    pid_t pid = fork();
    ASSERT_GE(pid, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";

    if (pid == 0) {
        cpu_set_t child;
        CPU_ZERO(&child);
        if (sched_getaffinity(0, sizeof(child), &child) != 0) {
            _exit(10);
        }

        for (int i = 0; i < CPU_SETSIZE; ++i) {
            if (CPU_ISSET(i, &child) != CPU_ISSET(i, &target)) {
                _exit(11);
            }
        }
        _exit(0);
    }

    int status = 0;
    ASSERT_EQ(pid, waitpid(pid, &status, 0))
        << "waitpid failed: errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "child exit status=" << WEXITSTATUS(status);
}

TEST_F(SchedAffinityFixture, EmptyMaskRejected) {
    cpu_set_t empty;
    CPU_ZERO(&empty);

    errno = 0;
    EXPECT_EQ(-1, sched_setaffinity(0, sizeof(empty), &empty));
    EXPECT_EQ(EINVAL, errno);
}

TEST_F(SchedAffinityFixture, NonexistentCpuIsDroppedWhenAnotherCpuIsAllowed) {
    constexpr int kNonexistentCpu = CPU_SETSIZE - 1;
    if (CPU_ISSET(kNonexistentCpu, &original_)) {
        GTEST_SKIP() << "highest cpu_set_t bit is available";
    }

    cpu_set_t requested = original_;
    CPU_SET(kNonexistentCpu, &requested);
    ASSERT_EQ(0, syscall(SYS_sched_setaffinity, 0, sizeof(requested), &requested))
        << strerror(errno);

    cpu_set_t actual;
    CPU_ZERO(&actual);
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(actual), &actual)) << strerror(errno);
    ExpectCpuSetEq(original_, actual);
}

TEST_F(SchedAffinityFixture, OnlyNonexistentCpuIsRejected) {
    constexpr int kNonexistentCpu = CPU_SETSIZE - 1;
    if (CPU_ISSET(kNonexistentCpu, &original_)) {
        GTEST_SKIP() << "highest cpu_set_t bit is available";
    }

    cpu_set_t requested;
    CPU_ZERO(&requested);
    CPU_SET(kNonexistentCpu, &requested);
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_setaffinity, 0, sizeof(requested), &requested));
    EXPECT_EQ(EINVAL, errno);
}

TEST_F(SchedAffinityFixture, LongMaskIgnoresNonzeroTail) {
    unsigned char requested[sizeof(cpu_set_t) + sizeof(unsigned long)] = {};
    memcpy(requested, &original_, sizeof(original_));
    requested[sizeof(cpu_set_t)] = 1;

    ASSERT_EQ(0, syscall(SYS_sched_setaffinity, 0, sizeof(requested), requested))
        << strerror(errno);

    cpu_set_t actual;
    CPU_ZERO(&actual);
    ASSERT_EQ(0, sched_getaffinity(0, sizeof(actual), &actual)) << strerror(errno);
    ExpectCpuSetEq(original_, actual);
}

TEST_F(SchedAffinityFixture, GetAffinityRejectsShortAndUnalignedLengths) {
    cpu_set_t result;
    CPU_ZERO(&result);
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_getaffinity, 0, sizeof(unsigned long) - 1, &result));
    EXPECT_EQ(EINVAL, errno);
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_getaffinity, 0, sizeof(result) - 1, &result));
    EXPECT_EQ(EINVAL, errno);
}

TEST_F(SchedAffinityFixture, SetAffinityFaultPrecedesMissingPid) {
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_setaffinity, INT_MAX - 1, sizeof(unsigned long),
                          reinterpret_cast<void*>(1)));
    EXPECT_EQ(EFAULT, errno);

    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_setaffinity, INT_MAX - 1, 0, nullptr));
    EXPECT_EQ(ESRCH, errno);
}

TEST_F(SchedAffinityFixture, LengthUsesUnsignedIntAbi) {
    constexpr unsigned long kHighLength = (1UL << 32) | sizeof(cpu_set_t);
    ASSERT_EQ(0, syscall(SYS_sched_setaffinity, 0, kHighLength, &original_)) << strerror(errno);

    cpu_set_t result;
    CPU_ZERO(&result);
    cpu_set_t baseline;
    CPU_ZERO(&baseline);
    const long expected_size = syscall(SYS_sched_getaffinity, 0, sizeof(baseline), &baseline);
    ASSERT_GT(expected_size, 0);
    EXPECT_EQ(expected_size, syscall(SYS_sched_getaffinity, 0, kHighLength, &result));
    ExpectCpuSetEq(original_, result);
}

TEST_F(SchedAffinityFixture, GetAffinityLengthMultiplyWrapsAsUnsignedInt) {
    cpu_set_t result;
    CPU_ZERO(&result);
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_getaffinity, 0, 1UL << 29, &result));
    EXPECT_EQ(EINVAL, errno);
}

TEST_F(SchedAffinityFixture, GetAffinityBadOutputPointerReturnsFault) {
    errno = 0;
    EXPECT_EQ(-1, syscall(SYS_sched_getaffinity, 0, sizeof(cpu_set_t),
                          reinterpret_cast<void*>(1)));
    EXPECT_EQ(EFAULT, errno);
}

TEST_F(SchedAffinityFixture, DifferentEffectiveUidCanReadButCannotSet) {
    if (geteuid() != 0) {
        GTEST_SKIP() << "requires root to create a real/effective UID split";
    }

    const pid_t parent = getpid();
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (setresuid(0, 1000, 0) != 0) _exit(40);

        cpu_set_t parent_mask;
        CPU_ZERO(&parent_mask);
        if (sched_getaffinity(parent, sizeof(parent_mask), &parent_mask) != 0) _exit(41);

        errno = 0;
        if (sched_setaffinity(parent, sizeof(parent_mask), &parent_mask) != -1) _exit(42);
        if (errno != EPERM) _exit(43);
        _exit(0);
    }

    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status));
}

TEST_F(SchedAffinityFixture, ChildCanUpdateOwnAffinityRoundTrip) {
    const int cpu0 = FirstCpu(original_);
    ASSERT_GE(cpu0, 0);
    const int cpu1 = NextCpu(original_, cpu0);
    const int target_cpu = (cpu1 >= 0) ? cpu1 : cpu0;

    pid_t pid = fork();
    ASSERT_GE(pid, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";

    if (pid == 0) {
        cpu_set_t target;
        cpu_set_t current;
        CPU_ZERO(&target);
        CPU_ZERO(&current);
        CPU_SET(target_cpu, &target);

        if (sched_setaffinity(0, sizeof(target), &target) != 0) {
            _exit(20);
        }
        if (sched_getaffinity(0, sizeof(current), &current) != 0) {
            _exit(21);
        }

        for (int i = 0; i < CPU_SETSIZE; ++i) {
            if (CPU_ISSET(i, &current) != CPU_ISSET(i, &target)) {
                _exit(22);
            }
        }
        _exit(0);
    }

    int status = 0;
    ASSERT_EQ(pid, waitpid(pid, &status, 0))
        << "waitpid failed: errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_TRUE(WIFEXITED(status)) << "child did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "child exit status=" << WEXITSTATUS(status);
}

TEST_F(SchedAffinityFixture, CurrentRunningThreadCanBeMigratedByAnotherThread) {
    const int src_cpu = FirstCpu(original_);
    ASSERT_GE(src_cpu, 0);
    const int dst_cpu = NextCpu(original_, src_cpu);
    if (dst_cpu < 0) {
        GTEST_SKIP() << "requires at least two allowed CPUs";
    }

    BusyWorkerState state;
    state.src_cpu = src_cpu;
    state.dst_cpu = dst_cpu;

    pthread_t thread {};
    ASSERT_EQ(0, pthread_create(&thread, nullptr, BusyWorker, &state));

    if (!WaitUntil(state.ready, 1, 100000)) {
        state.done.store(1, std::memory_order_release);
        void* result = nullptr;
        ASSERT_EQ(0, pthread_join(thread, &result));
        FAIL() << "worker did not become ready, setup errno="
               << state.setup_errno.load(std::memory_order_acquire);
    }
    const int worker_tid = state.tid.load(std::memory_order_acquire);
    ASSERT_GT(worker_tid, 0);

    ASSERT_EQ(0, SetOneCpu(worker_tid, dst_cpu))
        << "sched_setaffinity(worker) failed: errno=" << errno << " (" << strerror(errno)
        << ")";
    EXPECT_TRUE(WaitUntil(state.seen_dst, 1, 200000))
        << "worker did not reach destination CPU, last cpu="
        << state.last_cpu.load(std::memory_order_acquire);

    state.done.store(1, std::memory_order_release);
    void* result = nullptr;
    ASSERT_EQ(0, pthread_join(thread, &result));
    EXPECT_EQ(nullptr, result);
}

struct CpuTicks {
    long long busy;
    long long idle;
};

CpuTicks ReadCpuTicks(int cpu) {
    FILE* stats = fopen("/proc/stat", "r");
    if (!stats) return {};
    char line[256];
    const auto target = "cpu" + std::to_string(cpu);
    CpuTicks ticks{};
    while (fgets(line, sizeof(line), stats)) {
        char name[32];
        long long user, nice, system, idle;
        if (sscanf(line, "%31s %lld %lld %lld %lld", name, &user, &nice, &system, &idle) == 5 &&
            name == target) {
            ticks = {user + nice + system, idle};
            break;
        }
    }
    fclose(stats);
    return ticks;
}

TEST_F(SchedAffinityFixture, RunnableThreadCanUseAnIdleCpuAfterWideningAffinity) {
    const int first = FirstCpu(original_);
    const int second = NextCpu(original_, first);
    if (second < 0) GTEST_SKIP() << "Requires two CPUs";
    ASSERT_EQ(0, SetOneCpu(0, first));

    // Both tasks start on the same CPU. Keep the peer pinned and runnable
    // so only the calling thread can relieve the overloaded runqueue.
    std::atomic<int> state{0};
    pthread_t peer;
    ASSERT_EQ(0, pthread_create(&peer, nullptr, [](void* arg) -> void* {
        auto& state = *static_cast<std::atomic<int>*>(arg);
        int initial = 0;
        state.compare_exchange_strong(initial, 1);
        while (state.load(std::memory_order_acquire) == 1) {}
        return nullptr;
    }, &state));
    const bool ready = WaitUntil(state, 1, 100000);
    const auto before = ReadCpuTicks(second);
    cpu_set_t pair = SingleCpuMask(first);
    CPU_SET(second, &pair);
    const int rc = sched_setaffinity(0, sizeof(pair), &pair);
    int cpu = first;
    // Do not sleep or yield: those would exercise wakeup placement.
    for (int i = 0; ready && rc == 0 && i < 32768 && cpu == first; ++i) {
        for (int j = 0; j < 65536; ++j) std::atomic_signal_fence(std::memory_order_seq_cst);
        cpu = CurrentCpu();
    }
    const auto after = cpu == first ? ReadCpuTicks(second) : CpuTicks{};
    state.store(2, std::memory_order_release);
    ASSERT_EQ(0, pthread_join(peer, nullptr));
    ASSERT_TRUE(ready);
    ASSERT_EQ(0, rc);
    // A tickless idle CPU may leave all counters unchanged.
    if (cpu == first && after.busy > before.busy && after.idle == before.idle) {
        GTEST_SKIP() << "Second CPU was busy with no observed idle time";
    }
    EXPECT_EQ(second, cpu);
}

TEST_F(SchedAffinityFixture, RunnableThreadCanRelieveAnOverloadedCpuWhileAllCpusAreBusy) {
    const int src = FirstCpu(original_);
    const int cpus = CPU_COUNT(&original_);
    if (cpus < 2) GTEST_SKIP() << "Requires two CPUs";
    ASSERT_EQ(0, SetOneCpu(0, src));

    // Pin one peer to every allowed CPU and one more to the source. Only
    // the caller can move, and no destination is idle when it widens its mask.
    std::vector<BusyWorkerState> peers(cpus + 1);
    std::vector<pthread_t> workers(peers.size());
    size_t started = 0;
    int target = src;
    for (; started < peers.size(); ++started) {
        peers[started].src_cpu = target;
        if (pthread_create(&workers[started], nullptr, BusyWorker, &peers[started]) != 0) break;
        if (started != 0) target = NextCpu(original_, target);
    }
    bool ready = started == peers.size();
    for (size_t i = 0; ready && i < started; ++i) {
        ready = WaitUntil(peers[i].ready, 1, 100000);
    }
    const int rc = sched_setaffinity(0, sizeof(original_), &original_);
    int cpu = src;
    for (int i = 0; ready && rc == 0 && i < 32768 && cpu == src; ++i) {
        for (int j = 0; j < 65536; ++j) std::atomic_signal_fence(std::memory_order_seq_cst);
        cpu = CurrentCpu();
    }
    for (size_t i = 0; i < started; ++i) peers[i].done.store(1, std::memory_order_release);
    for (size_t i = 0; i < started; ++i) EXPECT_EQ(0, pthread_join(workers[i], nullptr));
    ASSERT_TRUE(ready);
    ASSERT_EQ(0, rc);
    ASSERT_GE(cpu, 0);
    EXPECT_TRUE(CPU_ISSET(cpu, &original_));
    EXPECT_NE(src, cpu);
}

TEST_F(SchedAffinityFixture, CurrentThreadCanMigrateItself) {
    const int src_cpu = FirstCpu(original_);
    ASSERT_GE(src_cpu, 0);
    const int dst_cpu = NextCpu(original_, src_cpu);
    if (dst_cpu < 0) {
        GTEST_SKIP() << "requires at least two allowed CPUs";
    }

    ASSERT_EQ(0, SetOneCpu(0, src_cpu))
        << "sched_setaffinity(src) failed: errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_EQ(0, SetOneCpu(0, dst_cpu))
        << "sched_setaffinity(dst) failed: errno=" << errno << " (" << strerror(errno) << ")";

    bool reached_dst = false;
    for (int i = 0; i < 200000; ++i) {
        if (CurrentCpu() == dst_cpu) {
            reached_dst = true;
            break;
        }
        sched_yield();
    }

    EXPECT_TRUE(reached_dst) << "self migration did not reach destination CPU";
}

TEST_F(SchedAffinityFixture, OppositeMigrationsPreserveThreadIdentity) {
    const int first = FirstCpu(original_);
    const int second = NextCpu(original_, first);
    if (second < 0) {
        GTEST_SKIP() << "requires two allowed CPUs";
    }

    struct Worker {
        int from;
        int to;
        std::atomic<int> ready{0};
        std::atomic<int> start{0};
        int completed = 0;

        void Run() {
            const long tid = syscall(SYS_gettid);
            if (tid < 0 || SetOneCpu(0, from) != 0) {
                return;
            }
            ready.store(1, std::memory_order_release);
            if (!WaitUntil(start, 1, 200000)) {
                return;
            }
            for (; completed < 64; ++completed) {
                const int cpu = completed % 2 == 0 ? to : from;
                if (SetOneCpu(0, cpu) != 0 || sched_yield() != 0 ||
                    CurrentCpu() != cpu || syscall(SYS_gettid) != tid) {
                    return;
                }
            }
        }
    };

    Worker peer{second, first};
    Worker local{first, second};
    ASSERT_EQ(0, SetOneCpu(0, first));
    pthread_t thread;
    ASSERT_EQ(0, pthread_create(&thread, nullptr, [](void* arg) -> void* {
        static_cast<Worker*>(arg)->Run();
        return nullptr;
    }, &peer));
    const bool ready = WaitUntil(peer.ready, 1, 200000);
    peer.start.store(1, std::memory_order_release);
    local.start.store(1, std::memory_order_release);
    local.Run();
    ASSERT_EQ(0, pthread_join(thread, nullptr));
    EXPECT_TRUE(ready);
    EXPECT_EQ(64, peer.completed);
    EXPECT_EQ(64, local.completed);
}

TEST_F(SchedAffinityFixture, SameUidParentCanUpdateChildAffinity) {
    int ready_pipe[2];
    ASSERT_EQ(0, pipe(ready_pipe)) << "pipe failed: errno=" << errno << " (" << strerror(errno)
                                   << ")";

    pid_t helper = fork();
    ASSERT_GE(helper, 0) << "fork failed: errno=" << errno << " (" << strerror(errno) << ")";

    if (helper == 0) {
        close(ready_pipe[0]);
        close(ready_pipe[1]);

        const uid_t test_uid = (geteuid() == 0) ? static_cast<uid_t>(1000) : geteuid();
        if (setresuid(test_uid, test_uid, test_uid) != 0) {
            _exit(30);
        }

        cpu_set_t available;
        CPU_ZERO(&available);
        if (sched_getaffinity(0, sizeof(available), &available) != 0) {
            _exit(31);
        }

        const int cpu = FirstCpu(available);
        if (cpu < 0) {
            _exit(32);
        }

        cpu_set_t target;
        CPU_ZERO(&target);
        CPU_SET(cpu, &target);

        int sync_pipe[2];
        if (pipe(sync_pipe) != 0) {
            _exit(33);
        }

        pid_t child = fork();
        if (child < 0) {
            _exit(34);
        }

        if (child == 0) {
            close(sync_pipe[1]);
            char token = 0;
            if (read(sync_pipe[0], &token, sizeof(token)) != sizeof(token)) {
                _exit(40);
            }
            close(sync_pipe[0]);

            cpu_set_t current;
            CPU_ZERO(&current);
            if (sched_getaffinity(0, sizeof(current), &current) != 0) {
                _exit(41);
            }

            for (int i = 0; i < CPU_SETSIZE; ++i) {
                if (CPU_ISSET(i, &current) != CPU_ISSET(i, &target)) {
                    _exit(42);
                }
            }
            _exit(0);
        }

        close(sync_pipe[0]);
        if (sched_setaffinity(child, sizeof(target), &target) != 0) {
            _exit(35);
        }

        const char token = 'x';
        if (write(sync_pipe[1], &token, sizeof(token)) != sizeof(token)) {
            _exit(36);
        }
        close(sync_pipe[1]);

        int child_status = 0;
        if (waitpid(child, &child_status, 0) != child) {
            _exit(37);
        }
        if (!WIFEXITED(child_status)) {
            _exit(38);
        }
        _exit(WEXITSTATUS(child_status));
    }

    close(ready_pipe[0]);
    close(ready_pipe[1]);

    int status = 0;
    ASSERT_EQ(helper, waitpid(helper, &status, 0))
        << "waitpid failed: errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_TRUE(WIFEXITED(status)) << "helper did not exit normally, status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status)) << "helper exit status=" << WEXITSTATUS(status);
}

namespace {

// Own every child until reaped, including assertion/fork failure paths.
class WakeupChildren {
public:
    ~WakeupChildren() {
        for (pid_t pid : pids) {
            if (pid <= 0) continue;
            kill(pid, SIGKILL);
            while (waitpid(pid, nullptr, 0) < 0 && errno == EINTR) {}
        }
    }

    std::vector<pid_t> pids;
};

long long MonotonicMilliseconds() {
    timespec now {};
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) return -1;
    return static_cast<long long>(now.tv_sec) * 1000 + now.tv_nsec / 1000000;
}

}  // namespace

TEST_F(SchedAffinityFixture, StoppedChildResumesOnNewCpuAndSleepsAgain) {
    const int first = FirstCpu(original_);
    const int second = NextCpu(original_, first);
    if (second < 0) GTEST_SKIP() << "requires two allowed CPUs";

    constexpr int rounds = 8;
    WakeupChildren children;
    children.pids.reserve(1);
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        if (SetOneCpu(0, first) != 0) _exit(1);
        for (int i = 0; i < rounds; ++i) {
            if (raise(SIGSTOP) != 0) _exit(2);
            const int expected = i % 2 == 0 ? second : first;
            if (CurrentCpu() != expected) _exit(3);
            if (usleep(1000) != 0 || CurrentCpu() != expected) _exit(4);
        }
        _exit(0);
    }
    children.pids.push_back(child);
    const auto start = MonotonicMilliseconds();
    ASSERT_GE(start, 0);
    for (int i = 0; i <= rounds; ++i) {
        int status = 0;
        for (;;) {
            const pid_t result = waitpid(child, &status, WUNTRACED | WNOHANG);
            if (result == child) break;
            ASSERT_TRUE(result == 0 || (result < 0 && errno == EINTR));
            const auto now = MonotonicMilliseconds();
            ASSERT_GE(now, start);
            ASSERT_LT(now - start, 5000) << "round " << i;
            usleep(1000);
        }
        if (WIFEXITED(status) || WIFSIGNALED(status)) children.pids.clear();
        if (i == rounds) {
            ASSERT_TRUE(WIFEXITED(status));
            EXPECT_EQ(0, WEXITSTATUS(status));
            return;
        }
        ASSERT_TRUE(WIFSTOPPED(status)) << "round " << i << ", status " << status;
        ASSERT_EQ(SIGSTOP, WSTOPSIG(status));
        ASSERT_EQ(0, SetOneCpu(child, i % 2 == 0 ? second : first));
        ASSERT_EQ(0, kill(child, SIGCONT));
    }
}

TEST_F(SchedAffinityFixture, TimerWakeupsAndForkBurstCompleteOnBusyCpuPair) {
    const int first = FirstCpu(original_);
    const int second = NextCpu(original_, first);
    if (second < 0) {
        GTEST_SKIP() << "requires at least two allowed CPUs";
    }
    cpu_set_t pair;
    CPU_ZERO(&pair);
    CPU_SET(first, &pair);
    CPU_SET(second, &pair);
    ASSERT_EQ(0, sched_setaffinity(0, sizeof(pair), &pair));

    WakeupChildren children;
    // Keep both CPUs runnable so wakeup placement must compare rq load rather
    // than always taking the idle-CPU shortcut. These children never own a
    // kernel lock; alarms and the parent owner bound their lifetime.
    for (int cpu : {first, second}) {
        int ready[2];
        ASSERT_EQ(0, pipe(ready));
        const pid_t pid = fork();
        if (pid == 0) {
            close(ready[0]);
            alarm(10);
            if (SetOneCpu(0, cpu) != 0) _exit(51);
            const char token = 'r';
            if (write(ready[1], &token, 1) != 1) _exit(52);
            close(ready[1]);
            for (;;) asm volatile("" ::: "memory");
        }
        close(ready[1]);
        if (pid < 0) {
            close(ready[0]);
            FAIL() << "fork busy worker failed: " << strerror(errno);
        }
        children.pids.push_back(pid);
        char token = 0;
        ssize_t got;
        do {
            got = read(ready[0], &token, 1);
        } while (got < 0 && errno == EINTR);
        close(ready[0]);
        ASSERT_EQ(1, got);
        ASSERT_EQ('r', token);
    }

    constexpr int kSleepers = 8;
    constexpr int kWakeups = 32;
    for (int i = 0; i < kSleepers; ++i) {
        const pid_t pid = fork();
        ASSERT_GE(pid, 0);
        if (pid == 0) {
            alarm(10);
            cpu_set_t actual;
            CPU_ZERO(&actual);
            if (sched_getaffinity(0, sizeof(actual), &actual) != 0) _exit(53);
            for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
                if (CPU_ISSET(cpu, &actual) != CPU_ISSET(cpu, &pair)) _exit(54);
            }
            for (int round = 0; round < kWakeups; ++round) {
                timespec remaining {0, 1000000};
                while (nanosleep(&remaining, &remaining) != 0) {
                    if (errno != EINTR) _exit(55);
                }
                const int cpu = CurrentCpu();
                if (cpu != first && cpu != second) _exit(56);
            }
            _exit(0);
        }
        children.pids.push_back(pid);
    }

    const long long start = MonotonicMilliseconds();
    ASSERT_GE(start, 0);
    int completed = 0;
    while (completed < kSleepers) {
        for (size_t i = 2; i < children.pids.size(); ++i) {
            if (children.pids[i] <= 0) continue;
            int status = 0;
            const pid_t pid = waitpid(children.pids[i], &status, WNOHANG);
            if (pid < 0 && errno == EINTR) continue;
            ASSERT_GE(pid, 0);
            if (pid == 0) continue;
            children.pids[i] = 0;
            ++completed;
            ASSERT_TRUE(WIFEXITED(status)) << "sleeper status=" << status;
            ASSERT_EQ(0, WEXITSTATUS(status));
        }
        const long long now = MonotonicMilliseconds();
        ASSERT_GE(now, start);
        ASSERT_LT(now - start, 15000) << "incomplete timer wakeups="
                                   << kSleepers - completed;
        if (completed < kSleepers) usleep(1000);
    }
    for (size_t i = 0; i < 2; ++i) {
        int status = 0;
        pid_t result;
        do {
            result = waitpid(children.pids[i], &status, WNOHANG);
        } while (result < 0 && errno == EINTR);
        if (result > 0) children.pids[i] = 0;
        ASSERT_EQ(0, result) << "busy CPU worker exited before all timer wakeups";
    }
}

#ifdef __x86_64__
namespace {

constexpr int kGlobal = 1;
constexpr int kGlobalExpedited = 1 << 1;
constexpr int kRegisterGlobal = 1 << 2;
constexpr int kPrivate = 1 << 3;
constexpr int kRegisterPrivate = 1 << 4;
constexpr int kGetRegistrations = 1 << 9;

long Membarrier(int command, int flags = 0) {
    return syscall(SYS_membarrier, command, flags, 0);
}

void CheckMembarrier(const cpu_set_t& original) {
    constexpr int commands = kGlobal | kGlobalExpedited | kRegisterGlobal |
                             kPrivate | kRegisterPrivate | kGetRegistrations;
    const long supported = Membarrier(0);
    ASSERT_GE(supported, 0) << strerror(errno);
    ASSERT_EQ(commands, supported & commands);
    EXPECT_EQ(-1, Membarrier(0, 1));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, Membarrier(kPrivate | kGlobal));
    EXPECT_EQ(EINVAL, errno);
    ASSERT_EQ(0, Membarrier(kGetRegistrations));
    EXPECT_EQ(-1, Membarrier(kPrivate));
    EXPECT_EQ(EPERM, errno);
    ASSERT_EQ(0, Membarrier(kRegisterPrivate));
    EXPECT_EQ(0, Membarrier(kRegisterPrivate));

    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        const bool inherited = Membarrier(kGetRegistrations) == kRegisterPrivate &&
                               Membarrier(kPrivate) == 0;
        _exit(inherited && Membarrier(kRegisterGlobal) == 0 ? 0 : 1);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
    EXPECT_EQ(kRegisterPrivate, Membarrier(kGetRegistrations));
    EXPECT_EQ(0, Membarrier(kGlobal));
    EXPECT_EQ(0, Membarrier(kGlobalExpedited));

    const int first = FirstCpu(original);
    const int second = NextCpu(original, first);
    if (second < 0) return;
    ASSERT_EQ(0, SetOneCpu(0, first));

    // Only the caller issues a hardware barrier. A compiler barrier on
    // the peer must suffice to forbid both loads observing zero.
    constexpr int rounds = 256;
    std::atomic<int> start{0}, done{0}, x{0}, y{0};
    // Registration can wait for a grace period. Keep it outside the bounded
    // ordering rounds while still exercising simultaneous barrier senders.
    pthread_barrier_t phase;
    ASSERT_EQ(0, pthread_barrier_init(&phase, nullptr, 2));
    int observed = 0;
    std::thread peer([&] {
        EXPECT_EQ(0, SetOneCpu(0, second));
        EXPECT_EQ(0, Membarrier(kRegisterGlobal));
        pthread_barrier_wait(&phase);
        for (int i = 0; i < 32; ++i) EXPECT_EQ(0, Membarrier(kPrivate));
        pthread_barrier_wait(&phase);
        for (int i = 1; i <= rounds; ++i) {
            if (!WaitUntil(start, i, 100000)) return;
            y.store(1, std::memory_order_relaxed);
            std::atomic_signal_fence(std::memory_order_seq_cst);
            observed = x.load(std::memory_order_relaxed);
            done.store(i, std::memory_order_release);
        }
    });
    pthread_barrier_wait(&phase);
    // Exercise competing senders before testing ordering in one direction.
    for (int i = 0; i < 32; ++i) EXPECT_EQ(0, Membarrier(kPrivate));
    pthread_barrier_wait(&phase);
    int completed = 0;
    for (int i = 1; i <= rounds; ++i) {
        x.store(0, std::memory_order_relaxed);
        y.store(0, std::memory_order_relaxed);
        start.store(i, std::memory_order_release);
        x.store(1, std::memory_order_relaxed);
        const long result = Membarrier(kPrivate);
        const int local = y.load(std::memory_order_relaxed);
        EXPECT_EQ(0, result);
        if (!WaitUntil(done, i, 100000)) break;
        EXPECT_TRUE(local || observed);
        ++completed;
    }
    peer.join();
    EXPECT_EQ(0, pthread_barrier_destroy(&phase));
    EXPECT_EQ(rounds, completed);
    EXPECT_EQ(kRegisterPrivate | kRegisterGlobal, Membarrier(kGetRegistrations));
}

}  // namespace

TEST_F(SchedAffinityFixture, MembarrierRegistrationAndOrdering) {
    // Registration belongs to the address space and cannot be undone.
    // Leave the test runner unregistered for subsequent iterations.
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        CheckMembarrier(original_);
        _exit(HasFailure() ? 1 : 0);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}
#endif

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
