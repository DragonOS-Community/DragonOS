#include <gtest/gtest.h>

#include <cerrno>
#include <cstdlib>
#include <fcntl.h>
#include <string>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

namespace {

class StatPath : public testing::Test {
protected:
    void SetUp() override {
        ASSERT_NE(nullptr, mkdtemp(directory_.data()));
        directory_created_ = true;
        directory_fd_ = open(directory_.c_str(), O_RDONLY | O_DIRECTORY);
        ASSERT_GE(directory_fd_, 0);
        file_fd_ = openat(directory_fd_, "child", O_CREAT | O_EXCL | O_RDWR, 0600);
        ASSERT_GE(file_fd_, 0);
        ASSERT_EQ(1, write(file_fd_, "x", 1));
    }

    void TearDown() override {
        if (file_fd_ >= 0) {
            close(file_fd_);
            unlinkat(directory_fd_, "child", 0);
        }
        if (directory_fd_ >= 0) {
            close(directory_fd_);
        }
        if (directory_created_) {
            rmdir(directory_.c_str());
        }
    }

    std::string directory_ = "/tmp/dunitest-stat-path-XXXXXX";
    bool directory_created_ = false;
    int directory_fd_ = -1;
    int file_fd_ = -1;
};

TEST_F(StatPath, LookupErrorsPrecedeOutputFaults) {
    const std::string missing = directory_ + "/missing";
#ifdef SYS_stat
    EXPECT_EQ(-1, syscall(SYS_stat, missing.c_str(), nullptr));
    EXPECT_EQ(ENOENT, errno);
#endif
#ifdef SYS_lstat
    EXPECT_EQ(-1, syscall(SYS_lstat, missing.c_str(), nullptr));
    EXPECT_EQ(ENOENT, errno);
#endif
#ifdef SYS_fstat
    EXPECT_EQ(-1, syscall(SYS_fstat, -1, nullptr));
    EXPECT_EQ(EBADF, errno);
#endif
#ifdef SYS_newfstatat
    EXPECT_EQ(-1, syscall(SYS_newfstatat, directory_fd_, "missing", nullptr, 0));
    EXPECT_EQ(ENOENT, errno);
#endif
    EXPECT_EQ(-1, syscall(SYS_statx, directory_fd_, "missing", 0, STATX_BASIC_STATS, nullptr));
    EXPECT_EQ(ENOENT, errno);
    EXPECT_EQ(-1, syscall(SYS_statfs, missing.c_str(), nullptr));
    EXPECT_EQ(ENOENT, errno);
    EXPECT_EQ(-1, syscall(SYS_fstatfs, -1, nullptr));
    EXPECT_EQ(EBADF, errno);

    // Existing objects reach the copyout step.
    EXPECT_EQ(-1, syscall(SYS_statx, directory_fd_, "child", 0, STATX_BASIC_STATS, nullptr));
    EXPECT_EQ(EFAULT, errno);
    EXPECT_EQ(-1, syscall(SYS_fstatfs, file_fd_, nullptr));
    EXPECT_EQ(EFAULT, errno);
}

TEST_F(StatPath, EmptyPathFlagUsesTheFdOnlyForAnEmptyPath) {
    struct stat result {};
    ASSERT_EQ(0, fstatat(directory_fd_, "", &result, AT_EMPTY_PATH));
    EXPECT_TRUE(S_ISDIR(result.st_mode));

    ASSERT_EQ(0, fstatat(directory_fd_, "child", &result, AT_EMPTY_PATH));
    EXPECT_TRUE(S_ISREG(result.st_mode));
    EXPECT_EQ(1, result.st_size);

    EXPECT_EQ(-1, fstatat(directory_fd_, "missing", &result, AT_EMPTY_PATH));
    EXPECT_EQ(ENOENT, errno);
    EXPECT_EQ(-1, fstatat(file_fd_, "child", &result, AT_EMPTY_PATH));
    EXPECT_EQ(ENOTDIR, errno);
}

TEST_F(StatPath, AbsolutePathIgnoresAnInvalidDirectoryFd) {
    const int invalid_fd = dup(directory_fd_);
    ASSERT_GE(invalid_fd, 0);
    ASSERT_EQ(0, close(invalid_fd));

    struct stat result {};
    const std::string path = directory_ + "/child";
    ASSERT_EQ(0, fstatat(invalid_fd, path.c_str(), &result, AT_EMPTY_PATH));
    EXPECT_TRUE(S_ISREG(result.st_mode));
    EXPECT_EQ(1, result.st_size);

    EXPECT_EQ(-1, fstatat(invalid_fd, "", &result, AT_EMPTY_PATH));
    EXPECT_EQ(EBADF, errno);
}

} // namespace

int main(int argc, char **argv) {
    testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
