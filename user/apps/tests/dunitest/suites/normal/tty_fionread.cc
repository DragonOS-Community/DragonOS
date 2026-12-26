#include <gtest/gtest.h>

#include "address_space_churn.h"

#include <errno.h>
#include <pty.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

namespace {

constexpr size_t kPageSize = 4096;
constexpr int kRounds = 20000;

TEST(TtyFionread, ResultStoreFaultsWhileAddressSpaceIsContended) {
    int master = -1;
    int slave = -1;
    ASSERT_EQ(0, openpty(&master, &slave, nullptr, nullptr, nullptr))
        << "openpty failed: errno=" << errno << " (" << strerror(errno) << ")";
    ASSERT_EQ(4, write(master, "abc\n", 4));

    dunitest::AddressSpaceChurn churn;

    for (int round = 0; round < kRounds; round++) {
        auto* result = static_cast<int*>(mmap(nullptr, kPageSize, PROT_READ | PROT_WRITE,
                                              MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
        ASSERT_NE(MAP_FAILED, result);
        ASSERT_EQ(0, ioctl(slave, FIONREAD, result))
            << "round " << round << ": errno=" << errno << " (" << strerror(errno) << ")";
        EXPECT_EQ(4, *result);
        munmap(result, kPageSize);
    }

    close(slave);
    close(master);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
