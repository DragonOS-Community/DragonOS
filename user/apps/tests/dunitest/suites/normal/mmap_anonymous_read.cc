#include <gtest/gtest.h>

#include <sys/mman.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include <thread>

namespace {

constexpr size_t kLength = 32 * 1024 * 1024;

// Force real loads before the first write, even in optimized builds.
void CheckPages(volatile unsigned char* data, size_t page_size, size_t stride, unsigned round) {
    const size_t pages = kLength / page_size;
    for (size_t i = 0; i < pages; ++i) {
        ASSERT_EQ(0, data[i * page_size]) << "initial page " << i;
    }
    if (stride == 0) return;

    auto marker = [round](size_t i) { return static_cast<unsigned char>(1 + (i + round) % 255); };
    for (size_t i = 0; i < pages; i += stride) {
        data[i * page_size] = marker(i);
    }
    for (size_t i = 0; i < pages; ++i) {
        const int expected = i % stride == 0 ? marker(i) : 0;
        ASSERT_EQ(expected, data[i * page_size]) << "after write, page " << i;
    }
}

void ExerciseMapping(bool touch, size_t stride) {
    const long page_size = sysconf(_SC_PAGESIZE);
    ASSERT_GT(page_size, 0);
    ASSERT_EQ(0u, kLength % page_size);
    for (unsigned round = 0; round < 3; ++round) {
        SCOPED_TRACE(round);
        void* addr = mmap(nullptr, kLength, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        ASSERT_NE(MAP_FAILED, addr);
        if (touch) {
            CheckPages(static_cast<volatile unsigned char*>(addr), page_size, stride, round);
        }
        ASSERT_EQ(0, munmap(addr, kLength));
        if (testing::Test::HasFatalFailure()) return;
    }
}

TEST(AnonymousMapping, Untouched) { ExerciseMapping(false, 0); }

TEST(AnonymousMapping, ReadOnly) { ExerciseMapping(true, 0); }

TEST(AnonymousMapping, WriteEveryHundredthPage) { ExerciseMapping(true, 100); }

TEST(AnonymousMapping, WriteAlternatePages) { ExerciseMapping(true, 2); }

TEST(AnonymousMapping, WriteEveryPage) { ExerciseMapping(true, 1); }

TEST(AnonymousMapping, UnmapSparseProtectedRangeKeepsNeighbors) {
    const long size = sysconf(_SC_PAGESIZE);
    ASSERT_GT(size, 0);
    const size_t page = size;
    // Span several leaf tables on 4 KiB, 512-entry page table architectures.
    for (size_t count : {31, 32, 33, 127, 128, 129, 513}) {
        SCOPED_TRACE(count);
        const size_t length = (3 * count - 2) * page;
        const size_t total = length + 2 * page;
        void* addr = mmap(nullptr, total, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        ASSERT_NE(MAP_FAILED, addr);
        auto* range = static_cast<unsigned char*>(addr) + page;
        range[-1] = 61;
        range[length] = 62;
        for (size_t offset = 0; offset < length; offset += 3 * page) range[offset] = 73;
        ASSERT_EQ(0, mprotect(range, length, PROT_NONE));
        ASSERT_EQ(0, munmap(range, length));
        EXPECT_EQ(61, range[-1]);
        EXPECT_EQ(62, range[length]);

        void* fresh = mmap(range, length, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        ASSERT_EQ(range, fresh);
        auto* bytes = static_cast<volatile unsigned char*>(fresh);
        for (size_t offset = 0; offset < length; offset += 3 * page) EXPECT_EQ(0, bytes[offset]);
        EXPECT_EQ(0, munmap(addr, total));
    }
}

class AnonymousFirstRead : public testing::Test {
  protected:
    void SetUp() override {
        const long size = sysconf(_SC_PAGESIZE);
        ASSERT_GT(size, 0);
        page = size;
        addr = mmap(nullptr, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        ASSERT_NE(MAP_FAILED, addr);
        bytes = static_cast<volatile unsigned char*>(addr);
        ASSERT_EQ(0, bytes[0]);
        ASSERT_EQ(0, bytes[page]);
    }

    void TearDown() override {
        if (addr != MAP_FAILED) {
            EXPECT_EQ(0, munmap(addr, 2 * page));
        }
    }

    size_t page = 0;
    void* addr = MAP_FAILED;
    volatile unsigned char* bytes = nullptr;
};

TEST_F(AnonymousFirstRead, RestoreWriteAfterProtectionChange) {
    ASSERT_EQ(0, mprotect(addr, page, PROT_NONE));
    ASSERT_EQ(0, mprotect(addr, page, PROT_READ | PROT_WRITE));
    bytes[0] = 42;
    EXPECT_EQ(42, bytes[0]);
    EXPECT_EQ(0, bytes[page]);
    ASSERT_EQ(0, madvise(addr, page, MADV_DONTNEED));
    EXPECT_EQ(0, bytes[0]);
}

TEST_F(AnonymousFirstRead, ForkKeepsWritesPrivate) {
    const pid_t pid = fork();
    ASSERT_GE(pid, 0);
    if (pid == 0) {
        bytes[0] = 17;
        _exit(bytes[0] == 17 && bytes[page] == 0 ? 0 : 1);
    }
    int status;
    ASSERT_EQ(pid, waitpid(pid, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
    EXPECT_EQ(0, bytes[0]);
    bytes[0] = 23;
    EXPECT_EQ(0, bytes[page]);
}

TEST_F(AnonymousFirstRead, ThreadWritesStayOnOnePage) {
    std::thread writer([this] { bytes[0] = 1; });
    bytes[1] = 2;
    writer.join();
    EXPECT_EQ(1, bytes[0]);
    EXPECT_EQ(2, bytes[1]);
    EXPECT_EQ(0, bytes[page]);
    EXPECT_EQ(0, bytes[page + 1]);
}

TEST_F(AnonymousFirstRead, LockAfterRead) {
    ASSERT_EQ(0, mlock(addr, page));
    bytes[0] = 7;
    EXPECT_EQ(7, bytes[0]);
    EXPECT_EQ(0, bytes[page]);
    EXPECT_EQ(0, munlock(addr, page));
}

TEST_F(AnonymousFirstRead, RemoteWritePrivatizesOnePage) {
    unsigned char value = 29;
    iovec local{&value, 1};
    iovec remote{addr, 1};
    ASSERT_EQ(1, process_vm_writev(getpid(), &local, 1, &remote, 1, 0));
    EXPECT_EQ(value, bytes[0]);
    EXPECT_EQ(0, bytes[page]);
}

TEST_F(AnonymousFirstRead, MovePreservesFirstWrite) {
    void* target = mmap(nullptr, 2 * page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    ASSERT_NE(MAP_FAILED, target);
    void* moved = mremap(addr, 2 * page, 2 * page, MREMAP_MAYMOVE | MREMAP_FIXED, target);
    if (moved == MAP_FAILED) {
        munmap(target, 2 * page);
        FAIL() << "mremap failed";
    }
    addr = moved;
    bytes = static_cast<volatile unsigned char*>(addr);
    EXPECT_EQ(target, addr);
    EXPECT_EQ(0, bytes[0]);
    bytes[page] = 37;
    EXPECT_EQ(37, bytes[page]);
    EXPECT_EQ(0, bytes[0]);
}

TEST_F(AnonymousFirstRead, KernelCopyAcrossBoundary) {
    int fds[2];
    ASSERT_EQ(0, pipe(fds));
    const ssize_t sent = write(fds[1], "xy", 2);
    close(fds[1]);
    const ssize_t received = read(fds[0], static_cast<char*>(addr) + page - 1, 2);
    close(fds[0]);
    ASSERT_EQ(2, sent);
    ASSERT_EQ(2, received);
    EXPECT_EQ('x', bytes[page - 1]);
    EXPECT_EQ('y', bytes[page]);
    EXPECT_EQ(0, bytes[0]);
    EXPECT_EQ(0, bytes[2 * page - 1]);
}

}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
