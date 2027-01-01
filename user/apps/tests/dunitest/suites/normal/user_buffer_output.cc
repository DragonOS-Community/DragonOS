#include <gtest/gtest.h>

#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <atomic>
#include <thread>
#include <vector>

TEST(UserBufferOutput, MincoreClipsEveryBatchAcrossMappings) {
    constexpr size_t pages = 513;
    const size_t page = sysconf(_SC_PAGESIZE);
    const size_t len = pages * page;
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, len, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    for (size_t i = 0; i < pages; ++i) {
        base[i * page] = 1;
    }
    ASSERT_EQ(0, mprotect(base + 17 * page, page, PROT_READ));
    std::vector<unsigned char> out(pages + 2, 0xa5);
    ASSERT_EQ(0, mincore(base, len, out.data() + 1)) << strerror(errno);
    EXPECT_EQ(0xa5, out.front());
    EXPECT_EQ(0xa5, out.back());
    for (size_t i = 1; i <= pages; ++i) {
        EXPECT_EQ(1, out[i] & 1) << i;
    }
    EXPECT_EQ(0, munmap(base, len));
}

TEST(UserBufferOutput, MincoreSparseAcrossTableAndBatchBoundaries) {
    const size_t page = sysconf(_SC_PAGESIZE);
    const size_t span = 512 * page;
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, 3 * span, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    // Leave the preceding table untouched. A missing entry must stop at
    // the table boundary even when the query begins partway through it.
    const size_t offset = 2 * span - reinterpret_cast<uintptr_t>(base) % span;
    auto* start = base + offset - 254 * page;
    start[254 * page] = 1;
    start[256 * page] = 1;
    unsigned char out[258] = {};
    for (size_t pages : {255u, 256u, 257u}) {
        out[pages] = 0xa5;
        ASSERT_EQ(0, mincore(start, pages * page, out));
        EXPECT_EQ(1, out[254]);
        if (pages == 257) {
            EXPECT_EQ(1, out[256]);
        }
        EXPECT_EQ(0xa5, out[pages]);
    }
    EXPECT_EQ(-1, mincore(start + 1, page, out));
    EXPECT_EQ(EINVAL, errno);
    ASSERT_EQ(0, mprotect(base, page, PROT_READ));
    EXPECT_EQ(-1, mincore(start, page, base));
    EXPECT_EQ(EFAULT, errno);
    ASSERT_EQ(0, munmap(start + page, page));
    EXPECT_EQ(-1, mincore(start, 3 * page, out));
    EXPECT_EQ(ENOMEM, errno);
    EXPECT_EQ(0, munmap(base, 3 * span));
}

TEST(UserBufferOutput, MincorePublishesMappedPrefixBeforeHole) {
    const size_t page = sysconf(_SC_PAGESIZE);
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, 3 * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    base[0] = 1;
    ASSERT_EQ(0, munmap(base + page, page));
    unsigned char out[] = {0xa5, 0xa5, 0xa5};
    EXPECT_EQ(-1, mincore(base, 3 * page, out));
    EXPECT_EQ(ENOMEM, errno);
    EXPECT_EQ(1, out[0]);
    EXPECT_EQ(0xa5, out[1]);
    EXPECT_EQ(0xa5, out[2]);

    // A missing input mapping fails before attempting the first output copy.
    ASSERT_EQ(0, mprotect(base + 2 * page, page, PROT_NONE));
    EXPECT_EQ(-1, mincore(base + page, page, base + 2 * page));
    EXPECT_EQ(ENOMEM, errno);
    EXPECT_EQ(0, munmap(base, 3 * page));
}

TEST(UserBufferOutput, MincoreOutputFaultUpdatesNextMappingResidency) {
    const size_t page = sysconf(_SC_PAGESIZE);
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, 2 * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    base[0] = 1;
    ASSERT_EQ(0, mprotect(base, page, PROT_READ));

    // Publishing the first VMA's result brings the second page into memory.
    ASSERT_EQ(0, mincore(base, 2 * page, base + page));
    EXPECT_EQ(1, base[page]);
    EXPECT_EQ(1, base[page + 1]);
    EXPECT_EQ(0, munmap(base, 2 * page));
}

TEST(UserBufferOutput, MincoreDefersOverlappingOutputWithinOneVma) {
    const size_t page = sysconf(_SC_PAGESIZE);
    constexpr size_t pages = 258;
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, pages * page, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0));
    ASSERT_NE(MAP_FAILED, base);
    base[0] = 1;
    ASSERT_EQ(0, mprotect(base, page, PROT_READ));

    // The first result faults in the penultimate page. The final page must
    // be sampled before the second VMA's output crosses the page boundary.
    auto* out = base + (pages - 1) * page - 256;
    ASSERT_EQ(0, mincore(base, pages * page, out));
    EXPECT_EQ(1, out[0]);
    EXPECT_EQ(1, out[pages - 2]);
    EXPECT_EQ(0, out[pages - 1]);
    EXPECT_EQ(0, munmap(base, pages * page));
}

TEST(UserBufferOutput, MincoreFileOffsetAndTruncation) {
    const size_t page = sysconf(_SC_PAGESIZE);
    char path[] = "./mincore-XXXXXX";
    const int fd = mkstemp(path);
    ASSERT_GE(fd, 0) << strerror(errno);
    ASSERT_EQ(0, unlink(path));
    ASSERT_EQ(0, ftruncate(fd, 4 * page));
    ASSERT_EQ(1, pwrite(fd, "x", 1, 2 * page));
    auto* base = static_cast<unsigned char*>(
        mmap(nullptr, 3 * page, PROT_READ, MAP_SHARED, fd, page));
    ASSERT_NE(MAP_FAILED, base);

    // No user PTE yet. The cached file page is at index 1 of this view.
    unsigned char out[3] = {};
    ASSERT_EQ(0, mincore(base, 3 * page, out));
    EXPECT_EQ(1, out[1]);
    EXPECT_EQ('x', base[page]);
    // During invalidation either residency value is valid. Check the exact
    // result only after the truncating thread has completed.
    std::atomic<bool> ready{false};
    int rc = -1;
    std::thread shrink([&] {
        while (!ready.load()) {
            std::this_thread::yield();
        }
        rc = ftruncate(fd, page);
    });
    ready.store(true);
    EXPECT_EQ(0, mincore(base, 3 * page, out));
    shrink.join();
    ASSERT_EQ(0, rc);
    for (auto value : out) {
        EXPECT_LE(value, 1);
    }
    ASSERT_EQ(0, mincore(base, 3 * page, out));
    for (auto value : out) {
        EXPECT_EQ(0, value);
    }
    EXPECT_EQ(0, munmap(base, 3 * page));
    EXPECT_EQ(0, close(fd));
}

TEST(UserBufferOutput, ScalarAndDescriptorResults) {
    unsigned cpu = ~0U;
    ASSERT_EQ(0, syscall(SYS_getcpu, &cpu, nullptr, nullptr));
    EXPECT_NE(~0U, cpu);
    struct rusage usage = {};
    EXPECT_EQ(0, getrusage(RUSAGE_SELF, &usage));
    int pair[2] = {-1, -1};
    ASSERT_EQ(0, socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
    EXPECT_NE(pair[0], pair[1]);
    EXPECT_EQ(0, close(pair[0]));
    EXPECT_EQ(0, close(pair[1]));
}

TEST(UserBufferOutput, GetcpuAttemptsBothRequestedOutputs) {
    const size_t page = sysconf(_SC_PAGESIZE);
    void* readonly = mmap(nullptr, page, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, readonly);

    unsigned node = ~0U;
    EXPECT_EQ(-1, syscall(SYS_getcpu, readonly, &node, nullptr));
    EXPECT_EQ(EFAULT, errno);
    EXPECT_NE(~0U, node);

    unsigned cpu = ~0U;
    EXPECT_EQ(-1, syscall(SYS_getcpu, &cpu, readonly, nullptr));
    EXPECT_EQ(EFAULT, errno);
    EXPECT_NE(~0U, cpu);
    EXPECT_EQ(0, munmap(readonly, page));
}

#if defined(SYS_getrlimit) && defined(SYS_setrlimit)
TEST(UserBufferOutput, LegacyRlimitRequiresItsBuffer) {
    EXPECT_EQ(-1, syscall(SYS_getrlimit, RLIMIT_NOFILE, nullptr));
    EXPECT_EQ(EFAULT, errno);
    EXPECT_EQ(-1, syscall(SYS_setrlimit, RLIMIT_NOFILE, nullptr));
    EXPECT_EQ(EFAULT, errno);

    // Only the setter reads user memory before checking the resource.
    EXPECT_EQ(-1, syscall(SYS_getrlimit, -1, nullptr));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, syscall(SYS_setrlimit, -1, nullptr));
    EXPECT_EQ(EFAULT, errno);
}
#endif

TEST(UserBufferOutput, PrlimitCopiesAroundTheUpdate) {
    EXPECT_EQ(0, syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, nullptr, nullptr));
    EXPECT_EQ(-1, syscall(SYS_prlimit64, -1, -1, MAP_FAILED, nullptr));
    EXPECT_EQ(EFAULT, errno);
    EXPECT_EQ(-1, syscall(SYS_prlimit64, -1, -1, nullptr, nullptr));
    EXPECT_EQ(ESRCH, errno);

    struct rlimit64 original{};
    ASSERT_EQ(0, syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, nullptr, &original));
    ASSERT_GT(original.rlim_cur, 0u);
    auto lowered = original;
    --lowered.rlim_cur;
    // A failed copy of the previous limit does not undo the update.
    long result = syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &lowered, MAP_FAILED);
    int error = errno;
    struct rlimit64 previous{};
    ASSERT_EQ(0, syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &original, &previous));
    EXPECT_EQ(-1, result);
    EXPECT_EQ(EFAULT, error);
    EXPECT_EQ(lowered.rlim_cur, previous.rlim_cur);
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
