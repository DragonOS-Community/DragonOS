#include <gtest/gtest.h>

#include <cerrno>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <sys/mman.h>
#include <fcntl.h>
#include <sched.h>
#include <string>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <unistd.h>

namespace {

class WriteLifetimeHint : public testing::Test {
 protected:
  void SetUp() override {
    fd = mkstemp(path);
    ASSERT_GE(fd, 0);
  }

  void TearDown() override {
    if (other >= 0) close(other);
    if (fd >= 0) {
      close(fd);
      unlink(path);
    }
  }

  void ExpectHint(int file, uint64_t expected) {
    uint64_t hint = UINT64_MAX;
    ASSERT_EQ(0, fcntl(file, F_GET_RW_HINT, &hint));
    EXPECT_EQ(expected, hint);
  }

  char path[sizeof("/tmp/dunitest_hint_XXXXXX")] = "/tmp/dunitest_hint_XXXXXX";
  int fd = -1;
  int other = -1;
};

TEST_F(WriteLifetimeHint, SharesAcrossIndependentOpensAndClears) {
  const std::string alias = std::string(path) + ".alias";
  ASSERT_EQ(0, link(path, alias.c_str()));
  other = open(alias.c_str(), O_RDONLY);
  ASSERT_EQ(0, unlink(alias.c_str()));
  ASSERT_GE(other, 0);
  ExpectHint(fd, 0);
  uint64_t hint = RWH_WRITE_LIFE_EXTREME;
  ASSERT_EQ(0, fcntl(other, F_SET_RW_HINT, &hint));
  ExpectHint(fd, hint);
  hint = RWH_WRITE_LIFE_NOT_SET;
  ASSERT_EQ(0, fcntl(fd, F_SET_RW_HINT, &hint));
  ExpectHint(other, 0);
}

TEST_F(WriteLifetimeHint, RejectsInvalidValuesWithoutChangingState) {
  uint64_t hint = RWH_WRITE_LIFE_SHORT;
  ASSERT_EQ(0, fcntl(fd, F_SET_RW_HINT, &hint));
  for (uint64_t invalid : {6ULL, (1ULL << 32) + RWH_WRITE_LIFE_SHORT}) {
    EXPECT_EQ(-1, fcntl(fd, F_SET_RW_HINT, &invalid));
    EXPECT_EQ(EINVAL, errno);
  }
  ExpectHint(fd, hint);
}

TEST_F(WriteLifetimeHint, CopiesTheFullHintInTheRequestedDirection) {
  const size_t page = getpagesize();
  auto *mem = static_cast<char *>(mmap(nullptr, 2 * page, PROT_READ | PROT_WRITE,
                                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(MAP_FAILED, mem);
  char *arg = mem + page - sizeof(uint32_t);
  uint64_t hint = RWH_WRITE_LIFE_LONG;
  memcpy(arg, &hint, sizeof(hint));
  EXPECT_EQ(0, mprotect(mem + page, page, PROT_READ));
  EXPECT_EQ(0, fcntl(fd, F_SET_RW_HINT, arg));
  EXPECT_EQ(-1, fcntl(fd, F_GET_RW_HINT, arg));
  EXPECT_EQ(EFAULT, errno);

  EXPECT_EQ(0, mprotect(mem + page, page, PROT_NONE));
  memset(arg, 0, sizeof(uint32_t));
  EXPECT_EQ(-1, fcntl(fd, F_SET_RW_HINT, arg));
  EXPECT_EQ(EFAULT, errno);
  ExpectHint(fd, hint);
  EXPECT_EQ(0, munmap(mem, 2 * page));
}

TEST_F(WriteLifetimeHint, ChecksDescriptorBeforeCommandAndBuffer) {
  other = open(path, O_PATH);
  ASSERT_GE(other, 0);
  for (int cmd : {F_GET_RW_HINT, F_SET_RW_HINT, F_GET_FILE_RW_HINT, F_SET_FILE_RW_HINT}) {
    EXPECT_EQ(-1, fcntl(other, cmd, nullptr));
    EXPECT_EQ(EBADF, errno);
    EXPECT_EQ(-1, fcntl(fd, cmd, nullptr));
    EXPECT_EQ(cmd == F_GET_RW_HINT || cmd == F_SET_RW_HINT ? EFAULT : EINVAL, errno);
  }
}

TEST(FcntlPipeHint, SharedByBothEnds) {
  int ends[2];
  ASSERT_EQ(0, pipe(ends));
  uint64_t hint = RWH_WRITE_LIFE_LONG;
  EXPECT_EQ(0, fcntl(ends[1], F_SET_RW_HINT, &hint));
  hint = 0;
  EXPECT_EQ(0, fcntl(ends[0], F_GET_RW_HINT, &hint));
  EXPECT_EQ(RWH_WRITE_LIFE_LONG, hint);
  close(ends[0]);
  close(ends[1]);
}

TEST(FcntlSpecialHint, SharesAnonymousInodeAcrossEventfds) {
  int a = eventfd(0, 0);
  int b = eventfd(0, 0);
  ASSERT_GE(a, 0);
  ASSERT_GE(b, 0);
  uint64_t saved = 0;
  ASSERT_EQ(0, fcntl(a, F_GET_RW_HINT, &saved));
  uint64_t value = saved == RWH_WRITE_LIFE_SHORT ? RWH_WRITE_LIFE_LONG : RWH_WRITE_LIFE_SHORT;
  EXPECT_EQ(0, fcntl(a, F_SET_RW_HINT, &value));
  uint64_t readback = UINT64_MAX;
  EXPECT_EQ(0, fcntl(b, F_GET_RW_HINT, &readback));
  EXPECT_EQ(0, fcntl(a, F_SET_RW_HINT, &saved));
  EXPECT_EQ(value, readback);
  close(a);
  close(b);
}

TEST(FcntlSpecialHint, SocketAndProcFileKeepIndependentHints) {
  int sock = socket(AF_UNIX, SOCK_DGRAM, 0);
  int proc = open("/proc/self/status", O_RDONLY);
  ASSERT_GE(sock, 0);
  ASSERT_GE(proc, 0);
  uint64_t value = RWH_WRITE_LIFE_SHORT;
  EXPECT_EQ(0, fcntl(sock, F_SET_RW_HINT, &value));
  value = RWH_WRITE_LIFE_LONG;
  EXPECT_EQ(0, fcntl(proc, F_SET_RW_HINT, &value));
  value = UINT64_MAX;
  EXPECT_EQ(0, fcntl(sock, F_GET_RW_HINT, &value));
  EXPECT_EQ(RWH_WRITE_LIFE_SHORT, value);
  EXPECT_EQ(0, fcntl(proc, F_GET_RW_HINT, &value));
  EXPECT_EQ(RWH_WRITE_LIFE_LONG, value);
  value = 0;
  EXPECT_EQ(0, fcntl(proc, F_SET_RW_HINT, &value));
  close(sock);
  close(proc);
}

TEST(FcntlSpecialHint, DeviceOpensShareTheInodeNotTheConnection) {
  for (const char* path : {"/dev/null", "/dev/fuse"}) {
    int a = open(path, O_RDWR | O_NONBLOCK);
    if (a < 0 && errno == ENOENT && std::string(path) == "/dev/fuse") continue;
    ASSERT_GE(a, 0) << path;
    int b = open(path, O_RDWR | O_NONBLOCK);
    ASSERT_GE(b, 0) << path;
    uint64_t saved = UINT64_MAX;
    ASSERT_EQ(0, fcntl(a, F_GET_RW_HINT, &saved)) << path;
    uint64_t value = saved == RWH_WRITE_LIFE_SHORT ? RWH_WRITE_LIFE_LONG : RWH_WRITE_LIFE_SHORT;
    EXPECT_EQ(0, fcntl(a, F_SET_RW_HINT, &value)) << path;
    uint64_t readback = UINT64_MAX;
    EXPECT_EQ(0, fcntl(b, F_GET_RW_HINT, &readback)) << path;
    EXPECT_EQ(0, fcntl(a, F_SET_RW_HINT, &saved)) << path;
    EXPECT_EQ(value, readback) << path;
    close(a);
    close(b);
  }
}

// A mount captures its namespace. Switching namespaces must not retarget
// open descriptors, even when the underlying directory tree is shared.
static bool CheckMountHints(const char* type, int flag) {
  if (unshare(CLONE_NEWNS | flag) ||
      mount(nullptr, "/", nullptr, MS_REC | MS_PRIVATE, nullptr)) return false;
  if (mount("tmpfs", "/tmp", "tmpfs", 0, nullptr)) return false;
  auto open_root = [type](const char* path) {
    if (mkdir(path, 0700) || mount(type, path, type, 0, nullptr)) return -1;
    return open(path, O_RDONLY | O_DIRECTORY);
  };
  auto get = [](int fd) -> uint64_t {
    uint64_t hint = 0;
    return fcntl(fd, F_GET_RW_HINT, &hint) ? UINT64_MAX : hint;
  };
  int a = open_root("/tmp/a");
  int b = open_root("/tmp/b");
  struct stat first = {}, second = {};
  if (fstat(a, &first) || fstat(b, &second) ||
      first.st_dev != second.st_dev || first.st_ino != second.st_ino) return false;
  uint64_t hint = RWH_WRITE_LIFE_LONG;
  if (fcntl(a, F_SET_RW_HINT, &hint) || get(b) != hint) return false;
  // fsopen captures the original namespace even if creation happens later.
  int context = syscall(SYS_fsopen, type, 0);
  if (context < 0 || unshare(flag)) return false;
  if (syscall(SYS_fsconfig, context, FSCONFIG_CMD_CREATE, nullptr, nullptr, 0)) return false;
  int tree = syscall(SYS_fsmount, context, 0, 0);
  struct stat captured = {};
  if (fstat(tree, &captured) || captured.st_dev != first.st_dev ||
      captured.st_ino != first.st_ino) return false;
  close(tree);
  close(context);
  int c = open_root("/tmp/c");
  int d = open_root("/tmp/d");
  struct stat current = {};
  if (fstat(c, &current) || current.st_dev == first.st_dev) return false;
  if (get(c) != 0 || get(d) != 0) return false;
  hint = RWH_WRITE_LIFE_MEDIUM;
  if (fcntl(c, F_SET_RW_HINT, &hint) || get(d) != hint ||
      get(a) != RWH_WRITE_LIFE_LONG || get(b) != RWH_WRITE_LIFE_LONG) return false;
  close(c);
  if (umount("/tmp/c") || umount2("/tmp/d", MNT_DETACH)) return false;
  // The detached descriptor keeps the old superblock active until close.
  int pinned = open_root("/tmp/pinned");
  if (get(pinned) != hint || get(d) != hint) return false;
  close(d);
  close(pinned);
  if (umount("/tmp/pinned")) return false;
  // Linux pins an internal mqueue mount for the IPC namespace.
  int reopened = open_root("/tmp/e");
  if (flag == CLONE_NEWNET) return get(reopened) == 0;
  struct stat after = {};
  return !fstat(reopened, &after) && after.st_dev == current.st_dev &&
         after.st_ino == current.st_ino && get(reopened) == hint;
}

TEST(FcntlSpecialHint, MountsShareHintsWithinTheirNamespace) {
  if (geteuid() != 0) GTEST_SKIP() << "requires mount privileges";
  for (int flag : {CLONE_NEWNET, CLONE_NEWIPC}) {
    const char* type = flag == CLONE_NEWNET ? "sysfs" : "mqueue";
    pid_t pid = fork();
    ASSERT_GE(pid, 0);
    if (!pid) _exit(CheckMountHints(type, flag) ? 0 : 1);
    int status;
    ASSERT_EQ(pid, waitpid(pid, &status, 0));
    EXPECT_EQ(0, status) << type;
  }
}

}  // namespace

int main(int argc, char** argv) {
  testing::InitGoogleTest(&argc, argv);
  return RUN_ALL_TESTS();
}
