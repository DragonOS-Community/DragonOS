#include <gtest/gtest.h>

#include <sys/mman.h>
#include <unistd.h>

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

}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
