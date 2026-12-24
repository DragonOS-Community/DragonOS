#include <gtest/gtest.h>

#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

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

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
