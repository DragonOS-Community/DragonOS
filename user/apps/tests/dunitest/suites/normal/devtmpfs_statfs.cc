#include <gtest/gtest.h>

#include <cerrno>
#include <climits>
#include <cstring>
#include <fcntl.h>
#include <sys/statfs.h>
#include <unistd.h>

namespace {
constexpr long kTmpfsMagic = 0x01021994;
constexpr unsigned long kStatFsValid = 0x0020;

void ExpectDevtmpfsMetadata(const struct statfs& info, long page_size) {
    EXPECT_EQ(kTmpfsMagic, info.f_type);
    EXPECT_EQ(page_size, info.f_bsize);
    EXPECT_EQ(page_size, info.f_frsize);
    EXPECT_EQ(NAME_MAX, info.f_namelen);
    EXPECT_GT(info.f_blocks, 0u);
    EXPECT_LE(info.f_bfree, info.f_blocks);
    EXPECT_EQ(info.f_bfree, info.f_bavail);
    EXPECT_NE(0u, static_cast<unsigned long>(info.f_flags) & kStatFsValid);
}

TEST(DevtmpfsStatfs, ReportsCapacityAndMetadataByPathAndFd) {
    const long page_size = sysconf(_SC_PAGESIZE);
    ASSERT_GT(page_size, 0);

    {
        SCOPED_TRACE("statfs /dev");
        struct statfs info {};
        ASSERT_EQ(0, statfs("/dev", &info)) << strerror(errno);
        ExpectDevtmpfsMetadata(info, page_size);
    }
    {
        SCOPED_TRACE("fstatfs /dev");
        const int fd = open("/dev", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        ASSERT_GE(fd, 0) << strerror(errno);
        struct statfs info {};
        const int result = fstatfs(fd, &info);
        const int error = errno;
        EXPECT_EQ(0, close(fd)) << strerror(errno);
        ASSERT_EQ(0, result) << strerror(error);
        ExpectDevtmpfsMetadata(info, page_size);
    }
}

TEST(VfsStatfs, FrsizeFallsBackToBsizeWhenUnset) {
    for (const char* path : {"/dev", "/sys", "/dev/pts", "/sys/fs/cgroup"}) {
        SCOPED_TRACE(path);
        struct statfs info {};
        ASSERT_EQ(0, statfs(path, &info)) << strerror(errno);
        EXPECT_GT(info.f_bsize, 0);
        EXPECT_EQ(info.f_bsize, info.f_frsize);
    }
}
}  // namespace

int main(int argc, char** argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
