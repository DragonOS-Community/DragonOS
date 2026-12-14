#include <gtest/gtest.h>

#include <errno.h>
#include <pthread.h>
#include <sched.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

#include <atomic>
#include <cstdint>
#include <vector>

namespace {

// Threads of one address space change their mappings concurrently on several
// CPUs. Each change sends TLB shootdowns to the other CPUs that run the address
// space, while those CPUs contend for the same kernel locks, possibly spinning
// with interrupts disabled. A CPU spinning on a contended spin lock answers
// pending shootdowns from the lock's wait loop; otherwise the lock holder,
// waiting for that answer, and the spinner would wait for each other. The test
// checks that the run finishes and every page keeps the data last written to it.

constexpr int kPagesPerThread = 8;
constexpr int kIterations = 150;

struct Shared {
    char* base;
    size_t page;
    int threads;
    std::atomic<int> ready{0};
    std::atomic<bool> go{false};
    std::atomic<uint64_t> hot{0};
    std::atomic<int> errors{0};
};

uint64_t Stamp(int thread, int iteration, int page) {
    return (static_cast<uint64_t>(thread) << 40) | (static_cast<uint64_t>(iteration) << 16) |
           static_cast<uint64_t>(page);
}

struct Worker {
    Shared* shared;
    int index;
};

void* WorkerMain(void* arg) {
    auto* worker = static_cast<Worker*>(arg);
    Shared* s = worker->shared;
    const size_t span = kPagesPerThread * s->page;
    char* own = s->base + static_cast<size_t>(worker->index) * span;

    s->ready.fetch_add(1);
    while (!s->go.load()) {
        sched_yield();
    }
    for (int it = 0; it < kIterations; ++it) {
        if (mprotect(own, span, PROT_READ) != 0) {
            s->errors.fetch_add(1);
        }
        if (mprotect(own, span, PROT_READ | PROT_WRITE) != 0) {
            s->errors.fetch_add(1);
        }
        if (it % 5 == 4) {
            // Replace one page with a fresh zero page.
            char* victim = own + static_cast<size_t>(it % kPagesPerThread) * s->page;
            if (munmap(victim, s->page) != 0 ||
                mmap(victim, s->page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) !=
                    victim) {
                s->errors.fetch_add(1);
            } else if (*reinterpret_cast<uint64_t*>(victim) != 0) {
                s->errors.fetch_add(1);
            }
        }
        for (int p = 0; p < kPagesPerThread; ++p) {
            *reinterpret_cast<uint64_t*>(own + static_cast<size_t>(p) * s->page) = Stamp(worker->index, it, p);
        }
        s->hot.fetch_add(1);
    }
    for (int p = 0; p < kPagesPerThread; ++p) {
        if (*reinterpret_cast<uint64_t*>(own + static_cast<size_t>(p) * s->page) !=
            Stamp(worker->index, kIterations - 1, p)) {
            s->errors.fetch_add(1);
        }
    }
    return nullptr;
}

TEST(TlbShootdownLockContention, ConcurrentMappingChangesFinishWithIntactData) {
    const long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    if (cpus < 2) {
        GTEST_SKIP() << "needs at least two CPUs";
    }
    const pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        alarm(50);
        Shared shared;
        shared.page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
        shared.threads = static_cast<int>(cpus * 2 > 8 ? 8 : (cpus * 2 < 4 ? 4 : cpus * 2));
        const size_t length = static_cast<size_t>(shared.threads) * kPagesPerThread * shared.page;
        void* base = mmap(nullptr, length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (base == MAP_FAILED) {
            _exit(10);
        }
        shared.base = static_cast<char*>(base);
        std::vector<pthread_t> threads(shared.threads);
        std::vector<Worker> workers(shared.threads);
        for (int i = 0; i < shared.threads; ++i) {
            workers[i] = {&shared, i};
            if (pthread_create(&threads[i], nullptr, WorkerMain, &workers[i]) != 0) {
                _exit(11);
            }
        }
        while (shared.ready.load() != shared.threads) {
            sched_yield();
        }
        shared.go.store(true);
        for (pthread_t thread : threads) {
            pthread_join(thread, nullptr);
        }
        if (shared.hot.load() != static_cast<uint64_t>(shared.threads) * kIterations) {
            _exit(12);
        }
        _exit(shared.errors.load() == 0 ? 0 : 13);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status)) << "child status=" << status;
    EXPECT_EQ(0, WEXITSTATUS(status));
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
