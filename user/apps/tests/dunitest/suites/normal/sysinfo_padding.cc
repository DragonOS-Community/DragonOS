#include <gtest/gtest.h>

#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <unistd.h>

namespace {

void ExpectZeroPadding(const char* when, int call) {
    uint8_t buffer[sizeof(struct sysinfo)];
    memset(buffer, 0xaa, sizeof(buffer));
    ASSERT_EQ(0, syscall(SYS_sysinfo, buffer));

    for (size_t offset = 84; offset < 88; ++offset) {
        EXPECT_EQ(0, buffer[offset]) << "offset " << offset << " " << when << ", call " << call;
    }
    for (size_t offset = 108; offset < 112; ++offset) {
        EXPECT_EQ(0, buffer[offset]) << "offset " << offset << " " << when << ", call " << call;
    }
}

// sysinfo(2) copies the whole 64-bit struct to userspace, including the holes
// before totalhigh and after mem_unit. Linux zeroes them.
TEST(Sysinfo, PaddingBytesAreZero) {
    static_assert(sizeof(struct sysinfo) == 112, "unexpected struct sysinfo size");

    // The holes pick up whatever the previous syscall left on the kernel stack,
    // so run other syscalls between samples.
    for (int call = 0; call < 8; ++call) {
        struct stat st;
        ASSERT_EQ(0, stat("/", &st));
        ExpectZeroPadding("after stat", call);

        usleep(1000);
        ExpectZeroPadding("after usleep", call);
    }
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
