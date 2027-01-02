#include <gtest/gtest.h>

#include <errno.h>
#include <linux/mempolicy.h>
#include <sys/syscall.h>
#include <unistd.h>

TEST(GetMempolicy, DefaultAndAllowedNodesInitializeTheRequestedWords) {
    int policy = -1;
    unsigned long mask[] = {~0UL, ~0UL, ~0UL};
    ASSERT_EQ(0, syscall(SYS_get_mempolicy, &policy, mask, 128UL, 0UL, 0UL));
    EXPECT_EQ(MPOL_DEFAULT, policy);
    EXPECT_EQ(0UL, mask[0]);
    EXPECT_EQ(0UL, mask[1]);
    EXPECT_EQ(~0UL, mask[2]);

    policy = -1;
    mask[0] = mask[1] = ~0UL;
    ASSERT_EQ(0, syscall(SYS_get_mempolicy, &policy, mask, 128UL, 0UL, MPOL_F_MEMS_ALLOWED));
    EXPECT_EQ(0, policy);
    EXPECT_EQ(1UL, mask[0]);
    EXPECT_EQ(0UL, mask[1]);
    EXPECT_EQ(~0UL, mask[2]);
}

TEST(GetMempolicy, OnlyRequestedOutputsConstrainTheQuery) {
    int policy = -1;
    ASSERT_EQ(0, syscall(SYS_get_mempolicy, &policy, nullptr, 4096UL, 0UL, 0UL));
    EXPECT_EQ(MPOL_DEFAULT, policy);
    unsigned long mask = ~0UL;
    EXPECT_EQ(-1, syscall(SYS_get_mempolicy, nullptr, &mask, 0UL, 0UL, 0UL));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, syscall(SYS_get_mempolicy, &policy, nullptr, 0UL, 0UL, MPOL_F_NODE));
    EXPECT_EQ(EINVAL, errno);
    EXPECT_EQ(-1, syscall(SYS_get_mempolicy, &policy, nullptr, 0UL, &mask, 0UL));
    EXPECT_EQ(EINVAL, errno);
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
