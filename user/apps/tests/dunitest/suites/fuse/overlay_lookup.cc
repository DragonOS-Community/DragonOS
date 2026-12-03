#include <gtest/gtest.h>
#include <string>
#include <sys/wait.h>
#include "fuse_gtest_common.h"

namespace {
class OverlayLowerLookup : public ::testing::Test {
protected:
    std::string root, lower, empty, merged;
    int fuse_fd = -1, dirfd = -1;
    bool serving = false, fuse_mounted = false, overlay_mounted = false;
    pthread_t thread{};
    fuse_daemon_args daemon{};
    volatile int stop = 0, initialized = 0;
    volatile uint32_t lookups = 0;

    void SetUp() override {
        char pattern[] = "/tmp/overlay_lower_XXXXXX";
        ASSERT_NE(mkdtemp(pattern), nullptr);
        root = pattern;
        lower = root + "/fuse";
        empty = root + "/empty";
        merged = root + "/merged";
        for (const auto& dir : {lower, empty, merged})
            ASSERT_EQ(0, mkdir(dir.c_str(), 0755));
        fuse_fd = open("/dev/fuse", O_RDWR);
        ASSERT_GE(fuse_fd, 0);
        daemon.fd = fuse_fd;
        daemon.stop = &stop;
        daemon.init_done = &initialized;
        daemon.stop_on_destroy = 1;
        daemon.enable_write_ops = 1;
        daemon.lookup_count = &lookups;
        ASSERT_EQ(0, pthread_create(&thread, nullptr, fuse_daemon_thread, &daemon));
        serving = true;
        auto options = "fd=" + std::to_string(fuse_fd) + ",rootmode=040755,user_id=0,group_id=0";
        ASSERT_EQ(0, mount("none", lower.c_str(), "fuse", 0, options.c_str())) << strerror(errno);
        fuse_mounted = true;
        ASSERT_EQ(0, fuseg_wait_init(&initialized));
        const std::string directory = lower + "/dir";
        ASSERT_EQ(0, mkdir(directory.c_str(), 0755)) << strerror(errno);
        ASSERT_EQ(0, fuseg_write_file((directory + "/existing").c_str(), "x")) << strerror(errno);
        options = "lowerdir=" + directory + ":" + empty;
        ASSERT_EQ(0, mount("overlay", merged.c_str(), "overlay", MS_RDONLY, options.c_str()))
            << strerror(errno);
        overlay_mounted = true;
        dirfd = open(merged.c_str(), O_DIRECTORY | O_RDONLY);
        ASSERT_GE(dirfd, 0);
    }

    void TearDown() override {
        if (dirfd >= 0) close(dirfd);
        if (overlay_mounted) EXPECT_EQ(0, umount(merged.c_str()));
        if (fuse_mounted) EXPECT_EQ(0, umount(lower.c_str()));
        stop = 1;
        if (fuse_fd >= 0) close(fuse_fd);
        if (serving) pthread_join(thread, nullptr);
        for (const auto& dir : {merged, empty, lower, root})
            if (!dir.empty()) rmdir(dir.c_str());
    }
};

TEST_F(OverlayLowerLookup, RepeatedMissingNameSkipsLowerProbe) {
    struct stat st{};
    const uint32_t before = lookups;
    ASSERT_EQ(-1, fstatat(dirfd, "missing", &st, 0));
    ASSERT_EQ(ENOENT, errno);
    uint32_t first = lookups;
    ASSERT_GT(first, before);
    ASSERT_EQ(-1, fstatat(dirfd, "missing", &st, 0));
    ASSERT_EQ(ENOENT, errno);
    EXPECT_EQ(first, static_cast<uint32_t>(lookups));

    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0)
        _exit(fstatat(dirfd, "missing", &st, 0) == -1 && errno == ENOENT ? 0 : 1);
    int status;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    ASSERT_EQ(0, WEXITSTATUS(status));
    const uint32_t after_child = lookups;
    EXPECT_GT(after_child, first);
    ASSERT_EQ(-1, fstatat(dirfd, "missing", &st, 0));
    ASSERT_EQ(ENOENT, errno);
    EXPECT_EQ(after_child, static_cast<uint32_t>(lookups));
}

TEST_F(OverlayLowerLookup, ParentGetattrFailureDoesNotHideExistingChild) {
    struct stat st{};
    // Fail each successive parent refresh in this lookup. The number of
    // refreshes depends on the path walker and directory version checks.
    for (unsigned int nth = 1;; ++nth) {
        __atomic_store_n(&daemon.dir_getattrs_before_failure, nth, __ATOMIC_RELAXED);
        int result = fstatat(dirfd, "existing", &st, 0);
        int saved_errno = errno;
        unsigned int left = __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u,
                                                 __ATOMIC_RELAXED);
        if (left) {
            EXPECT_GT(nth, 1u);
            ASSERT_EQ(0, result) << strerror(saved_errno);
            break;
        }
        if (result < 0) EXPECT_EQ(ENOENT, saved_errno);
        ASSERT_EQ(0, fstatat(dirfd, "existing", &st, 0)) << "parent refresh " << nth;
        ASSERT_TRUE(S_ISREG(st.st_mode));
    }
}
} // namespace

int main(int argc, char **argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
