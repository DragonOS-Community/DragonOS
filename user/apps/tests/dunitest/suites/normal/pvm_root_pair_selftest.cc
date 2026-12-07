#include <gtest/gtest.h>

#include <cerrno>
#include <cinttypes>
#include <cstdio>
#include <string>
#include <fcntl.h>
#include <sys/mman.h>
#include <unistd.h>

namespace {

constexpr char kPath[] = "/sys/kernel/debug/mm/pvm_root_pair_selftest";
constexpr int kSlots[] = {8, 9};
constexpr size_t kPageSize = 4096;

bool ReadRootSlots(uint64_t (&slots)[4]) {
    const int fd = open(kPath, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        return false;
    }
    char report[160] = {};
    const ssize_t count = read(fd, report, sizeof(report) - 1);
    const int close_result = close(fd);
    unsigned user_high = 0;
    unsigned supervisor_high = 0;
    unsigned io_pages = 0;
    return count > 0 && close_result == 0 &&
           std::sscanf(report, "user_high=%u supervisor_high=%u io_pages=%u\nuser_low=%" SCNx64
                               " %" SCNx64 " %" SCNx64 " %" SCNx64,
                       &user_high, &supervisor_high, &io_pages, &slots[0], &slots[1], &slots[2], &slots[3]) == 7 &&
           user_high == 1 && supervisor_high > 0 && io_pages > 0;
}

TEST(PvmRootPairSelftest, MirrorsNewSlotsAndClearsThemOnLastUnmap) {
    const int probe = open(kPath, O_RDONLY | O_CLOEXEC);
    if (probe < 0 && errno == ENOENT) {
        GTEST_SKIP() << "requires x86_64 KERNEL_FEATURES=pvm,mm_selftest";
    }
    ASSERT_GE(probe, 0) << "root pair check failed: errno=" << errno;
    ASSERT_EQ(close(probe), 0);

    uint64_t slots[4];
    ASSERT_TRUE(ReadRootSlots(slots));
    void* mappings[2] = {MAP_FAILED, MAP_FAILED};
    for (int index = 0; index < 2; ++index) {
        EXPECT_EQ(slots[0] & (UINT64_C(1) << kSlots[index]), 0u);
        void* const base = reinterpret_cast<void*>(static_cast<uint64_t>(kSlots[index]) << 39);
        mappings[index] = mmap(base, kPageSize, PROT_READ | PROT_WRITE,
                               MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
        EXPECT_EQ(mappings[index], base);
        if (mappings[index] == base) {
            *static_cast<volatile unsigned char*>(mappings[index]) = 1;
        }
    }
    const bool checked = ReadRootSlots(slots);
    EXPECT_TRUE(checked);
    if (checked) {
        for (int slot : kSlots) {
            EXPECT_NE(slots[0] & (UINT64_C(1) << slot), 0u);
        }
    }
    for (void* mapping : mappings) {
        if (mapping != MAP_FAILED) {
            EXPECT_EQ(munmap(mapping, kPageSize), 0);
        }
    }
    ASSERT_TRUE(ReadRootSlots(slots));
    for (int slot : kSlots) {
        EXPECT_EQ(slots[0] & (UINT64_C(1) << slot), 0u);
    }
}

TEST(PvmRootPairSelftest, RollsBackSecondRootDenialAndRetries) {
    const int fd = open("/sys/kernel/debug/mm/pvm_root_allocation_selftest", O_RDONLY | O_CLOEXEC);
    if (fd < 0 && errno == ENOENT) {
        GTEST_SKIP() << "requires x86_64 KERNEL_FEATURES=pvm,mm_selftest";
    }
    ASSERT_GE(fd, 0) << "root pair allocation check failed: errno=" << errno;
    char report[256];
    const ssize_t count = read(fd, report, sizeof(report));
    EXPECT_EQ(close(fd), 0);
    ASSERT_GT(count, 0);
    EXPECT_EQ(std::string(report, static_cast<size_t>(count)),
              "second_root_denial=ok\nsecond_root_frame_denial=ok\nfirst_frame_returned=ok\n"
              "charge_rollback=ok\nretry_two_roots=ok\nroot_tracking_unchanged=ok\n"
              "host_user_root_unchanged=ok\n");
}

}

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
