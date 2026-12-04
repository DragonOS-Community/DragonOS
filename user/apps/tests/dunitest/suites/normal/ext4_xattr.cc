#include <gtest/gtest.h>

#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/magic.h>
#include <linux/posix_acl.h>
#include <linux/posix_acl_xattr.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/xattr.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <string>
#include <vector>

namespace {

constexpr long kExt4SuperMagic = 0xEF53;

class TempFile {
  public:
    TempFile() {
        char tmpl[] = "/root/dunitest_ext4_xattr_XXXXXX";
        fd_ = mkstemp(tmpl);
        if (fd_ >= 0) {
            path_ = tmpl;
        }
    }

    ~TempFile() {
        if (fd_ >= 0) {
            close(fd_);
        }
        if (!path_.empty()) {
            unlink(path_.c_str());
        }
    }

    TempFile(const TempFile&) = delete;
    TempFile& operator=(const TempFile&) = delete;

    bool valid() const {
        return fd_ >= 0;
    }

    const char* path() const {
        return path_.c_str();
    }

    int fd() const {
        return fd_;
    }

  private:
    std::string path_;
    int fd_ = -1;
};

void ExpectValue(const char* path, const char* name, const char* expected) {
    char buf[32] = {};
    errno = 0;
    ssize_t n = getxattr(path, name, buf, sizeof(buf));
    ASSERT_EQ(static_cast<ssize_t>(strlen(expected)), n)
        << "getxattr failed errno=" << errno << " (" << strerror(errno) << ")";
    EXPECT_EQ(0, memcmp(buf, expected, strlen(expected)));
}

bool IsXattrUnsupported(int err) {
    return err == ENOTSUP || err == ENOSYS || err == EOPNOTSUPP;
}

std::vector<std::string> SplitXattrList(const std::vector<char>& list, ssize_t len) {
    std::vector<std::string> names;
    size_t start = 0;
    for (size_t i = 0; i < static_cast<size_t>(len); ++i) {
        if (list[i] == '\0') {
            names.emplace_back(list.data() + start, i - start);
            start = i + 1;
        }
    }
    EXPECT_EQ(static_cast<size_t>(len), start) << "xattr list is not NUL terminated";
    return names;
}

bool ContainsName(const std::vector<std::string>& names, const char* name) {
    return std::find(names.begin(), names.end(), name) != names.end();
}

std::vector<std::string> ExpectListContains(const char* path, const char* name) {
    errno = 0;
    ssize_t needed = listxattr(path, nullptr, 0);
    EXPECT_GT(needed, 0) << "listxattr size failed errno=" << errno << " (" << strerror(errno)
                         << ")";
    if (needed <= 0) {
        return {};
    }

    if (needed > 1) {
        std::vector<char> small(static_cast<size_t>(needed - 1));
        errno = 0;
        EXPECT_EQ(-1, listxattr(path, small.data(), small.size()));
        EXPECT_EQ(ERANGE, errno);
    }

    std::vector<char> list(static_cast<size_t>(needed));
    errno = 0;
    ssize_t n = listxattr(path, list.data(), list.size());
    EXPECT_EQ(needed, n) << "listxattr value failed errno=" << errno << " (" << strerror(errno)
                         << ")";
    if (n != needed) {
        return {};
    }

    auto names = SplitXattrList(list, n);
    EXPECT_TRUE(ContainsName(names, name)) << "xattr list does not contain " << name;
    return names;
}

void CheckNamedAccessAcl(char* dir, long expected_fs) {
    if (geteuid() != 0) {
        GTEST_SKIP() << "requires changing filesystem credentials";
    }
    ASSERT_NE(nullptr, mkdtemp(dir));
    struct Fixture {
        std::string file;
        const char* dir;
        ~Fixture() {
            unlink(file.c_str());
            unlink((std::string(dir) + "/renamed").c_str());
            rmdir((std::string(dir) + "/child").c_str());
            rmdir(dir);
        }
    } fixture{std::string(dir) + "/file", dir};
    struct statfs fs = {};
    ASSERT_EQ(0, statfs(dir, &fs));
    if (fs.f_type != expected_fs) {
        GTEST_SKIP() << "requires the selected backing filesystem";
    }
    ASSERT_EQ(0, chmod(dir, 0755));
    int fd = open(fixture.file.c_str(), O_CREAT | O_EXCL | O_RDWR, 0600);
    ASSERT_GE(fd, 0);
    ASSERT_EQ(0, close(fd));
    struct {
        posix_acl_xattr_header header;
        posix_acl_xattr_entry entries[5];
    } acl = {{POSIX_ACL_XATTR_VERSION}, {
        {ACL_USER_OBJ, 7, UINT32_MAX}, {ACL_USER, 6, 12345}, {ACL_GROUP_OBJ, 0, UINT32_MAX},
        {ACL_MASK, 6, UINT32_MAX}, {ACL_OTHER, 0, UINT32_MAX}}};
    constexpr char name[] = "system.posix_acl_access";
    ASSERT_EQ(0, setxattr(fixture.file.c_str(), name, &acl, sizeof(acl), 0));
    ASSERT_EQ(0, chmod(fixture.file.c_str(), 0640));
    acl.entries[0].e_perm = 6;
    acl.entries[3].e_perm = 4;
    decltype(acl) actual = {};
    ASSERT_EQ(static_cast<ssize_t>(sizeof(actual)),
              getxattr(fixture.file.c_str(), name, &actual, sizeof(actual)));
    EXPECT_EQ(0, memcmp(&acl, &actual, sizeof(acl)));
    acl.entries[0].e_perm = acl.entries[1].e_perm = acl.entries[3].e_perm = 7;
    ASSERT_EQ(0, setxattr(dir, name, &acl, sizeof(acl), 0));
    pid_t child = fork();
    ASSERT_GE(child, 0);
    if (child == 0) {
        // Enter the fixture before dropping credentials so /root's search
        // permissions do not determine the result.
        if (chdir(dir) || setgroups(0, nullptr) || setgid(23456) || setuid(12345)) {
            _exit(1);
        }
        int reader = open("file", O_RDONLY);
        if (reader < 0 || close(reader)) {
            _exit(2);
        }
        errno = 0;
        if (open("file", O_WRONLY) != -1 || errno != EACCES) {
            _exit(3);
        }
        if (mkdir("child", 0700) || rename("file", "renamed") ||
            unlink("renamed") || rmdir("child")) {
            _exit(4);
        }
        _exit(0);
    }
    int status = 0;
    ASSERT_EQ(child, waitpid(child, &status, 0));
    ASSERT_TRUE(WIFEXITED(status));
    EXPECT_EQ(0, WEXITSTATUS(status));
}

}  // namespace

TEST(Ext4Xattr, NamedAccessAclControlsFileAndDirectoryOperations) {
    char dir[] = "/root/dunitest_acl_open_XXXXXX";
    CheckNamedAccessAcl(dir, kExt4SuperMagic);
}

class TmpfsXattr : public ::testing::Test {
  protected:
    char mountpoint_[64] = "/tmp/dunitest_tmpfs_acl_XXXXXX";
    bool mounted_ = false;

    void SetUp() override {
        ASSERT_NE(nullptr, mkdtemp(mountpoint_));
        ASSERT_EQ(0, mount("tmpfs", mountpoint_, "tmpfs", 0, nullptr));
        mounted_ = true;
    }
    void TearDown() override {
        if (mounted_) {
            EXPECT_EQ(0, umount(mountpoint_));
        }
        rmdir(mountpoint_);
    }
};

TEST_F(TmpfsXattr, NamedAccessAclControlsFileAndDirectoryOperations) {
    std::string dir = std::string(mountpoint_) + "/open_XXXXXX";
    CheckNamedAccessAcl(dir.data(), TMPFS_MAGIC);
}

TEST_F(TmpfsXattr, DefaultAclUsesRequestedModeAndSurvivesDirectoryInheritance) {
    std::string pattern = std::string(mountpoint_) + "/default_XXXXXX";
    char* path = pattern.data();
    ASSERT_NE(nullptr, mkdtemp(path));
    const std::string dir = std::string(path) + "/sub";
    const std::string file = dir + "/report";
    struct Cleanup {
        const char* root;
        const std::string& dir;
        const std::string& file;
        mode_t mask;
        ~Cleanup() {
            umask(mask);
            unlink(file.c_str());
            rmdir(dir.c_str());
            rmdir(root);
        }
    } cleanup{path, dir, file, umask(0077)};
    struct {
        posix_acl_xattr_header header;
        posix_acl_xattr_entry entries[5];
    } acl = {{POSIX_ACL_XATTR_VERSION}, {
        {ACL_USER_OBJ, 7, UINT32_MAX}, {ACL_USER, 7, 12345}, {ACL_GROUP_OBJ, 0, UINT32_MAX},
        {ACL_MASK, 7, UINT32_MAX}, {ACL_OTHER, 0, UINT32_MAX}}};
    constexpr char def[] = "system.posix_acl_default";
    constexpr char access[] = "system.posix_acl_access";
    ASSERT_EQ(0, setxattr(path, def, &acl, sizeof(acl), XATTR_REPLACE));
    ASSERT_EQ(0, mkdir(dir.c_str(), 0770));
    decltype(acl) actual = {};
    ASSERT_EQ(sizeof(actual), getxattr(dir.c_str(), def, &actual, sizeof(actual)));
    ASSERT_EQ(0, memcmp(&acl, &actual, sizeof(acl)));
    int fd = open(file.c_str(), O_CREAT | O_EXCL | O_RDWR, 0640);
    ASSERT_GE(fd, 0);
    ASSERT_EQ(0, close(fd));
    struct stat st = {};
    ASSERT_EQ(0, stat(file.c_str(), &st));
    EXPECT_EQ(0640u, st.st_mode & 0777);
    acl.entries[0].e_perm = 6;
    acl.entries[3].e_perm = 4;
    ASSERT_EQ(sizeof(actual), getxattr(file.c_str(), access, &actual, sizeof(actual)));
    EXPECT_EQ(0, memcmp(&acl, &actual, sizeof(acl)));
    ExpectListContains(file.c_str(), access);
    fd = open(dir.c_str(), O_TMPFILE | O_RDWR, 0640);
    ASSERT_GE(fd, 0);
    EXPECT_EQ(sizeof(actual), fgetxattr(fd, access, &actual, sizeof(actual)));
    EXPECT_EQ(0, memcmp(&acl, &actual, sizeof(acl)));
    EXPECT_EQ(0, close(fd));
    const std::string symlink_path = dir + "/link";
    ASSERT_EQ(0, symlink("report", symlink_path.c_str()));
    errno = 0;
    EXPECT_EQ(-1, lgetxattr(symlink_path.c_str(), access, nullptr, 0));
    EXPECT_EQ(EOPNOTSUPP, errno);
    EXPECT_EQ(0, unlink(symlink_path.c_str()));
    ASSERT_EQ(0, removexattr(file.c_str(), access));
    EXPECT_EQ(0, removexattr(file.c_str(), access));
    EXPECT_EQ(-1, getxattr(file.c_str(), access, nullptr, 0));
    EXPECT_EQ(ENODATA, errno);
}

TEST(Ext4Xattr, ModeEquivalentAccessAclUpdatesModeWithoutStoringAnAttribute) {
    TempFile file;
    ASSERT_TRUE(file.valid()) << strerror(errno);
    struct statfs fs = {};
    ASSERT_EQ(0, fstatfs(file.fd(), &fs));
    if (fs.f_type != kExt4SuperMagic) {
        GTEST_SKIP() << "requires an ext4 backing";
    }
    const unsigned char acl[] = {
        2, 0, 0, 0,
        1, 0, 7, 0, 0xff, 0xff, 0xff, 0xff,
        4, 0, 5, 0, 0xff, 0xff, 0xff, 0xff,
        0x20, 0, 5, 0, 0xff, 0xff, 0xff, 0xff};
    constexpr char name[] = "system.posix_acl_access";
    ASSERT_EQ(0, fchmod(file.fd(), 0600));
    ASSERT_EQ(0, fsetxattr(file.fd(), name, acl, sizeof(acl), XATTR_REPLACE)) << strerror(errno);
    struct stat after = {};
    ASSERT_EQ(0, stat(file.path(), &after));
    EXPECT_EQ(0755u, after.st_mode & 07777);
    EXPECT_EQ(-1, getxattr(file.path(), name, nullptr, 0));
    EXPECT_EQ(ENODATA, errno);
}

TEST(Ext4Xattr, CreateReplaceFlagsAndFailurePreserveValue) {
    struct statfs st = {};
    ASSERT_EQ(0, statfs("/root", &st)) << "statfs(/root) failed: " << strerror(errno);
    if (st.f_type != kExt4SuperMagic) {
        GTEST_SKIP() << "/root is not ext4, f_type=0x" << std::hex << st.f_type;
    }

    TempFile file;
    ASSERT_TRUE(file.valid()) << "mkstemp failed: " << strerror(errno);

    constexpr const char* kName = "user.dragonos_ext4_flags";

    errno = 0;
    if (setxattr(file.path(), kName, "base", 4, 0) != 0) {
        if (IsXattrUnsupported(errno)) {
            GTEST_SKIP() << "xattr is not supported on ext4 path";
        }
        FAIL() << "initial setxattr failed errno=" << errno << " (" << strerror(errno) << ")";
    }
    ExpectValue(file.path(), kName, "base");

    errno = 0;
    EXPECT_EQ(-1, setxattr(file.path(), kName, "create", 6, XATTR_CREATE));
    EXPECT_EQ(EEXIST, errno);
    ExpectValue(file.path(), kName, "base");

    errno = 0;
    ASSERT_EQ(0, setxattr(file.path(), kName, "replace", 7, XATTR_REPLACE))
        << "replace existing failed errno=" << errno << " (" << strerror(errno) << ")";
    ExpectValue(file.path(), kName, "replace");

    constexpr const char* kMissing = "user.dragonos_ext4_missing";
    errno = 0;
    EXPECT_EQ(-1, setxattr(file.path(), kMissing, "value", 5, XATTR_REPLACE));
    EXPECT_EQ(ENODATA, errno);
    ExpectValue(file.path(), kName, "replace");

    errno = 0;
    ASSERT_EQ(0, setxattr(file.path(), kMissing, "created", 7, XATTR_CREATE))
        << "create missing failed errno=" << errno << " (" << strerror(errno) << ")";
    ExpectValue(file.path(), kMissing, "created");

    auto names = ExpectListContains(file.path(), kName);
    EXPECT_TRUE(ContainsName(names, kMissing)) << "xattr list does not contain " << kMissing;

    errno = 0;
    ASSERT_EQ(0, removexattr(file.path(), kName))
        << "removexattr existing failed errno=" << errno << " (" << strerror(errno) << ")";

    char buf[32] = {};
    errno = 0;
    EXPECT_EQ(-1, getxattr(file.path(), kName, buf, sizeof(buf)));
    EXPECT_EQ(ENODATA, errno);
    ExpectValue(file.path(), kMissing, "created");

    names = ExpectListContains(file.path(), kMissing);
    EXPECT_FALSE(ContainsName(names, kName)) << "removed xattr is still listed";

    errno = 0;
    EXPECT_EQ(-1, removexattr(file.path(), kName));
    EXPECT_EQ(ENODATA, errno);
}

TEST(Ext4Xattr, UnlinkWithAttributeKeepsFilesystemWritableAfterSync) {
    struct statfs st = {};
    ASSERT_EQ(0, statfs("/root", &st)) << strerror(errno);
    if (st.f_type != kExt4SuperMagic) {
        GTEST_SKIP() << "/root is not ext4";
    }
    {
        TempFile file;
        ASSERT_TRUE(file.valid()) << strerror(errno);
        ASSERT_EQ(0, setxattr(file.path(), "user.reclaim", "retained", 8, 0))
            << strerror(errno);
        // Leave the attribute attached when close/unlink triggers eviction.
    }
    int directory = open("/root", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    ASSERT_GE(directory, 0) << strerror(errno);
    int synced = syncfs(directory);
    int sync_error = errno;
    close(directory);
    ASSERT_EQ(0, synced) << "reclaim syncfs: " << strerror(sync_error);

    TempFile next;
    ASSERT_TRUE(next.valid()) << "creation after reclaim: " << strerror(errno);
    const char payload[] = "filesystem remains writable";
    ASSERT_EQ(static_cast<ssize_t>(sizeof(payload)), write(next.fd(), payload, sizeof(payload)))
        << strerror(errno);
    ASSERT_EQ(0, fsync(next.fd())) << "fsync after reclaim: " << strerror(errno);
}

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
