#include <dirent.h>
#include <gtest/gtest.h>
#include <memory>
#include <string>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include "fuse_gtest_common.h"

namespace {
class OverlayLowerLookup : public ::testing::Test {
protected:
    std::string root, lower, empty, merged;
    int fuse_fd = -1, dirfd = -1;
    bool serving = false, fuse_mounted = false, overlay_mounted = false;
    bool upper_mounted = false;
    pthread_t thread{};
    fuse_daemon_args daemon{};
    volatile int stop = 0, initialized = 0;
    volatile uint32_t lookups = 0;

    void CheckMergedDirectoryReopen(bool copy_up, bool replace_lower);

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
        if (upper_mounted) EXPECT_EQ(0, umount(empty.c_str()));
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
TEST_F(OverlayLowerLookup, UpperFileDoesNotRefreshShadowedLowerParent) {
    ASSERT_EQ(0, close(dirfd));
    dirfd = -1;
    ASSERT_EQ(0, umount(merged.c_str()));
    overlay_mounted = false;

    ASSERT_EQ(0, mount("tmpfs", empty.c_str(), "tmpfs", 0, nullptr));
    upper_mounted = true;
    const std::string upper = empty + "/upper", work = empty + "/work";
    ASSERT_EQ(0, mkdir(upper.c_str(), 0755));
    ASSERT_EQ(0, mkdir(work.c_str(), 0755));
    ASSERT_EQ(0, fuseg_write_file((upper + "/visible").c_str(), "upper"));
    ASSERT_EQ(0, fuseg_write_file((upper + "/new-lookup").c_str(), "second"));
    ASSERT_EQ(0, fuseg_write_file((lower + "/dir/masked").c_str(), "lower"));
    ASSERT_EQ(0, mknod((upper + "/masked").c_str(), S_IFCHR | 0600, makedev(0, 0)));
    ASSERT_EQ(0, mkdir((upper + "/merged-dir").c_str(), 0755));
    ASSERT_EQ(0, mkdir((lower + "/dir/merged-dir").c_str(), 0755));
    ASSERT_EQ(0, fuseg_write_file((upper + "/merged-dir/upper-child").c_str(), "nested"));

    const auto options = "lowerdir=" + lower + "/dir,upperdir=" + upper + ",workdir=" + work;
    ASSERT_EQ(0, mount("overlay", merged.c_str(), "overlay", 0, options.c_str()));
    overlay_mounted = true;
    dirfd = open(merged.c_str(), O_DIRECTORY | O_RDONLY);
    ASSERT_GE(dirfd, 0);

    struct stat st{};
    // Opening the parent FD must be enough to look up the first upper child.
    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int first_result = fstatat(dirfd, "visible", &st, 0);
    EXPECT_EQ(1u, __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED));
    EXPECT_EQ(0, first_result);
    ASSERT_EQ(0, fstatat(dirfd, "visible", &st, 0));
    ASSERT_EQ(5, st.st_size);

    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int upper_result = fstatat(dirfd, "new-lookup", &st, 0);
    const int upper_error = errno;
    const unsigned int lower_fault_pending = __atomic_exchange_n(
        &daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED);
    EXPECT_EQ(0, upper_result) << strerror(upper_error);
    if (upper_result == 0) EXPECT_EQ(6, st.st_size);
    EXPECT_EQ(1u, lower_fault_pending);

    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int masked_result = fstatat(dirfd, "masked", &st, 0);
    const int masked_error = errno;
    EXPECT_EQ(1u, __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED));
    EXPECT_EQ(-1, masked_result);
    EXPECT_EQ(ENOENT, masked_error);

    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int merged_result = fstatat(dirfd, "merged-dir", &st, 0);
    const int merged_error = errno;
    EXPECT_EQ(0u, __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED));
    EXPECT_EQ(-1, merged_result);
    EXPECT_EQ(ENOENT, merged_error);
    ASSERT_EQ(0, fstatat(dirfd, "merged-dir", &st, 0));
    EXPECT_TRUE(S_ISDIR(st.st_mode));

    const int nested = openat(dirfd, "merged-dir", O_DIRECTORY | O_RDONLY);
    ASSERT_GE(nested, 0);
    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int nested_result = fstatat(nested, "upper-child", &st, 0);
    EXPECT_EQ(1u, __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED));
    EXPECT_EQ(0, nested_result);
    if (nested_result == 0) EXPECT_EQ(6, st.st_size);
    EXPECT_EQ(0, close(nested));

    // Lower lookups still refresh the version and propagate the injected ENOENT.
    __atomic_store_n(&daemon.dir_getattrs_before_failure, 1u, __ATOMIC_RELAXED);
    const int lower_result = fstatat(dirfd, "existing", &st, 0);
    const int lower_error = errno;
    EXPECT_EQ(0u, __atomic_exchange_n(&daemon.dir_getattrs_before_failure, 0u, __ATOMIC_RELAXED));
    EXPECT_EQ(-1, lower_result);
    EXPECT_EQ(ENOENT, lower_error);
    EXPECT_EQ(0, fstatat(dirfd, "existing", &st, 0));
}

static void ExpectDirectoryDots(DIR* stream, ino_t inode, ino_t parent) {
    rewinddir(stream);
    bool dot = false, dotdot = false;
    while (const dirent* entry = readdir(stream)) {
        if (strcmp(entry->d_name, ".") == 0) {
            EXPECT_EQ(inode, entry->d_ino);
            dot = true;
        } else if (strcmp(entry->d_name, "..") == 0) {
            EXPECT_EQ(parent, entry->d_ino);
            dotdot = true;
        }
    }
    EXPECT_TRUE(dot);
    EXPECT_TRUE(dotdot);
}

TEST_F(OverlayLowerLookup, ReaddirKeepsDirectoryAliasInodeNumbers) {
    ASSERT_EQ(0, mkdir((lower + "/dir/nested").c_str(), 0755));
    struct stat parent{}, first_stat{}, second_stat{};
    ASSERT_EQ(0, fstat(dirfd, &parent));

    const auto close_directory = [](DIR* stream) { closedir(stream); };
    int first_fd = openat(dirfd, "nested", O_DIRECTORY | O_RDONLY);
    ASSERT_GE(first_fd, 0);
    std::unique_ptr<DIR, decltype(close_directory)> first(fdopendir(first_fd), close_directory);
    if (!first) close(first_fd);
    ASSERT_NE(nullptr, first);
    ASSERT_EQ(0, fstat(first_fd, &first_stat));

    // Refresh attributes of the same live lower node with a different attr.ino.
    __atomic_store_n(&daemon.dir_getattr_ino_delta, 1000, __ATOMIC_RELAXED);
    int second_fd = openat(dirfd, "nested", O_DIRECTORY | O_RDONLY);
    ASSERT_GE(second_fd, 0);
    std::unique_ptr<DIR, decltype(close_directory)> second(fdopendir(second_fd), close_directory);
    if (!second) close(second_fd);
    ASSERT_NE(nullptr, second);
    ASSERT_EQ(0, fstat(second_fd, &second_stat));
    ASSERT_NE(first_stat.st_ino, second_stat.st_ino);

    ExpectDirectoryDots(first.get(), first_stat.st_ino, parent.st_ino);
    ExpectDirectoryDots(second.get(), second_stat.st_ino, parent.st_ino);
    ExpectDirectoryDots(first.get(), first_stat.st_ino, parent.st_ino);
}

void OverlayLowerLookup::CheckMergedDirectoryReopen(bool copy_up, bool replace_lower) {
    ASSERT_EQ(0, close(dirfd));
    dirfd = -1;
    ASSERT_EQ(0, umount(merged.c_str()));
    overlay_mounted = false;

    ASSERT_EQ(0, mount("tmpfs", empty.c_str(), "tmpfs", 0, nullptr));
    upper_mounted = true;
    const std::string upper = empty + "/upper", work = empty + "/work";
    const std::string lower_child = lower + "/dir/nested";
    ASSERT_EQ(0, mkdir(upper.c_str(), 0755));
    ASSERT_EQ(0, mkdir(work.c_str(), 0755));
    if (!copy_up) ASSERT_EQ(0, mkdir((upper + "/nested").c_str(), 0755));
    ASSERT_EQ(0, mkdir(lower_child.c_str(), 0755));

    const auto options = "lowerdir=" + lower + "/dir,upperdir=" + upper + ",workdir=" + work;
    ASSERT_EQ(0, mount("overlay", merged.c_str(), "overlay", 0, options.c_str()));
    overlay_mounted = true;
    dirfd = open(merged.c_str(), O_DIRECTORY | O_RDONLY);
    ASSERT_GE(dirfd, 0);

    const auto close_directory = [](DIR* stream) { closedir(stream); };
    std::unique_ptr<DIR, decltype(close_directory)> old_overlay(
        opendir((merged + "/nested").c_str()), close_directory);
    ASSERT_NE(nullptr, old_overlay);
    std::unique_ptr<DIR, decltype(close_directory)> old_lower(
        opendir(lower_child.c_str()), close_directory);
    ASSERT_NE(nullptr, old_lower);
    struct stat old_attr{};
    ASSERT_EQ(0, fstat(::dirfd(old_lower.get()), &old_attr));
    struct stat old_overlay_attr{};
    ASSERT_EQ(0, fstat(::dirfd(old_overlay.get()), &old_overlay_attr));

    if (copy_up) {
        // Create through the already opened lower-only directory. This
        // attaches an upper while preserving the original directory object.
        const int child = openat(::dirfd(old_overlay.get()), "copied", O_CREAT | O_EXCL | O_WRONLY, 0600);
        ASSERT_GE(child, 0);
        ASSERT_EQ(0, close(child));
        struct stat upper_attr{};
        ASSERT_EQ(0, stat((upper + "/nested/copied").c_str(), &upper_attr));
    }

    // Change the parent version so reopening must revisit the directory lookup.
    ASSERT_EQ(0, fuseg_write_file((merged + "/refresh").c_str(), "x"));
    if (replace_lower) {
        __atomic_store_n(&daemon.replace_dir_generation_nodeid, old_attr.st_ino, __ATOMIC_RELAXED);
    }
    std::unique_ptr<DIR, decltype(close_directory)> new_lower(
        opendir(lower_child.c_str()), close_directory);
    ASSERT_NE(nullptr, new_lower);
    struct stat new_attr{};
    ASSERT_EQ(0, fstat(::dirfd(new_lower.get()), &new_attr));
    ASSERT_EQ(old_attr.st_ino, new_attr.st_ino);
    if (replace_lower) {
        ASSERT_EQ(-1, fstat(::dirfd(old_lower.get()), &old_attr));
        ASSERT_EQ(ESTALE, errno);
    }

    errno = 0;
    std::unique_ptr<DIR, decltype(close_directory)> reopened(
        opendir((merged + "/nested").c_str()), close_directory);
    const int error = errno;
    if (replace_lower) {
        EXPECT_EQ(nullptr, reopened);
        EXPECT_EQ(ESTALE, error);
    } else {
        ASSERT_NE(nullptr, reopened);
        struct stat reopened_attr{};
        ASSERT_EQ(0, fstat(::dirfd(reopened.get()), &reopened_attr));
        EXPECT_EQ(old_overlay_attr.st_ino, reopened_attr.st_ino);
    }
}

TEST_F(OverlayLowerLookup, ReopenMergedDirectoryRejectsRetiredLower) {
    CheckMergedDirectoryReopen(false, true);
}

TEST_F(OverlayLowerLookup, ReopenCopiedDirectoryRejectsRetiredLower) {
    CheckMergedDirectoryReopen(true, true);
}

TEST_F(OverlayLowerLookup, ReopenCopiedDirectoryKeepsLiveLower) {
    CheckMergedDirectoryReopen(true, false);
}

} // namespace

int main(int argc, char **argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
