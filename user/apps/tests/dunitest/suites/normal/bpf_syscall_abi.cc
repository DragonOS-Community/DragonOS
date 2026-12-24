#include <gtest/gtest.h>

#include <fcntl.h>
#include <linux/bpf.h>
#include <linux/capability.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

#include <array>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <string>

namespace {

bool HasEffectiveCapability(unsigned cap) {
  __user_cap_header_struct header{};
  header.version = _LINUX_CAPABILITY_VERSION_3;
  __user_cap_data_struct data[2]{};
  if (syscall(SYS_capget, &header, data) != 0) return false;
  return (data[cap / 32].effective & (uint32_t{1} << (cap % 32))) != 0;
}

bool HasNetAdmin() {
  return HasEffectiveCapability(CAP_NET_ADMIN);
}

int LoadConstant(uint32_t type, uint32_t flags = 0, uint32_t count = 2) {
  const bpf_insn program[] = {
      {BPF_ALU64 | BPF_MOV | BPF_K, BPF_REG_0, 0, 0, 1},
      {BPF_JMP | BPF_EXIT, 0, 0, 0, 0},
  };
  union bpf_attr attr{};
  attr.prog_type = type;
  attr.prog_flags = flags;
  attr.insn_cnt = count;
  attr.insns = count == 2 ? reinterpret_cast<uintptr_t>(program) : 0;
  attr.license = reinterpret_cast<uintptr_t>("GPL");
  int fd = syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof(attr));
  if (fd < 0) return errno;
  close(fd);
  return 0;
}

TEST(BpfSyscallAbi, ProgramLoadFlagsAndLimits) {
  if (!HasEffectiveCapability(CAP_SYS_ADMIN))
    GTEST_SKIP() << "Requires an administrative test process";
  constexpr uint32_t unknown = 1U << 31;
  EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER, unknown, 0), EINVAL);
  EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER, unknown), EINVAL);
  EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER, 0, 1000001), E2BIG);
  EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_TRACEPOINT, BPF_F_SLEEPABLE), EINVAL);
  EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_UNSPEC), EINVAL);
}

TEST(BpfSyscallAbi, ProgramLoadCapabilities) {
  __user_cap_header_struct header{};
  header.version = _LINUX_CAPABILITY_VERSION_3;
  __user_cap_data_struct data[2]{};
  ASSERT_EQ(syscall(SYS_capget, &header, data), 0);
  if (!(data[0].effective & (1U << CAP_SYS_ADMIN)))
    GTEST_SKIP() << "Requires an administrative test process";

  struct utsname system{};
  ASSERT_EQ(uname(&system), 0);
  const bool dragon = std::strstr(system.release, "dragonos") != nullptr;

  // Keep the test runner's credentials unchanged.
  const pid_t child = fork();
  ASSERT_GE(child, 0);
  if (child == 0) {
    if (data[1].permitted & (1U << (CAP_BPF - 32))) {
      data[0].effective = 0;
      data[1].effective = 1U << (CAP_BPF - 32);
      if (syscall(SYS_capset, &header, data) != 0) _exit(2);
      EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER), 0);
      EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_TRACEPOINT), EPERM);
      EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_CGROUP_DEVICE), EPERM);
    }
    for (auto& word : data) word.effective = 0;
    if (syscall(SYS_capset, &header, data) != 0) _exit(2);
    EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_TRACEPOINT), EPERM);
    EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_KPROBE), EPERM);
    EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_CGROUP_DEVICE), EPERM);
    const int socket = LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER);
    if (dragon || socket == 0) {
      EXPECT_EQ(socket, 0);
      EXPECT_EQ(LoadConstant(BPF_PROG_TYPE_SOCKET_FILTER, 0, 4097), E2BIG);
    } else {
      EXPECT_EQ(socket, EPERM);
    }
    _exit(HasFailure() ? 1 : 0);
  }
  int status;
  ASSERT_EQ(waitpid(child, &status, 0), child);
  ASSERT_TRUE(WIFEXITED(status));
  EXPECT_EQ(WEXITSTATUS(status), 0);
}

long Query(void* attr, size_t size) {
  return syscall(SYS_bpf, BPF_PROG_QUERY, attr, size);
}

union bpf_attr InvalidDeviceQuery() {
  union bpf_attr attr{};
  attr.query.target_fd = static_cast<uint32_t>(-1);
  attr.query.attach_type = BPF_CGROUP_DEVICE;
  return attr;
}

TEST(BpfSyscallAbi, InvalidFdWithNativeAndExtendedSize) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  auto attr = InvalidDeviceQuery();
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EBADF);

  std::array<unsigned char, 512> wide{};
  std::memcpy(wide.data(), &attr, sizeof(attr));
  errno = 0;
  EXPECT_EQ(Query(wide.data(), wide.size()), -1);
  EXPECT_EQ(errno, EBADF);
}

TEST(BpfSyscallAbi, UnknownTailMustBeZero) {
  auto attr = InvalidDeviceQuery();
  std::array<unsigned char, 512> wide{};
  std::memcpy(wide.data(), &attr, sizeof(attr));
  // Linux 6.6 knows 144 bytes. DragonOS's generated Rust binding includes
  // later fields; byte 144 must still be treated as unknown input.
  wide[144] = 1;
  errno = 0;
  EXPECT_EQ(Query(wide.data(), 152), -1);
  EXPECT_EQ(errno, E2BIG);
  wide[144] = 0;
  wide.back() = 1;
  errno = 0;
  EXPECT_EQ(Query(wide.data(), wide.size()), -1);
  EXPECT_EQ(errno, E2BIG);
  errno = 0;
  EXPECT_EQ(Query(nullptr, 4097), -1);
  EXPECT_EQ(errno, E2BIG);
}

TEST(BpfSyscallAbi, ZeroSizedNullAttributeDoesNotFaultKernel) {
  // The syscall may report an ordinary error after zero-initializing attr;
  // the important invariant is that size=0 never dereferences a null pointer.
  errno = 0;
  EXPECT_EQ(Query(nullptr, 0), -1);
  EXPECT_NE(errno, 0);
}

TEST(BpfSyscallAbi, InvalidAndNonCgroupFileDescriptors) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  const int fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
  ASSERT_GE(fd, 0);
  auto attr = InvalidDeviceQuery();
  attr.query.target_fd = fd;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EBADF);
  close(fd);

  const int cgroup_file = open("/sys/fs/cgroup/cgroup.controllers", O_RDONLY | O_CLOEXEC);
  if (cgroup_file >= 0) {
    attr.query.target_fd = cgroup_file;
    errno = 0;
    EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
    EXPECT_EQ(errno, EBADF);
    close(cgroup_file);
  }
}

TEST(BpfSyscallAbi, EmptyCgroupQueryAndFlagsValidation) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  const int fd = open("/sys/fs/cgroup", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (fd < 0) GTEST_SKIP() << "cgroup2 mount unavailable";
  auto attr = InvalidDeviceQuery();
  attr.query.target_fd = fd;
  attr.query.query_flags = BPF_F_QUERY_EFFECTIVE;
  attr.query.attach_flags = 123;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), 0) << errno;
  EXPECT_EQ(attr.query.attach_flags, 0u);

  attr.query.link_ids = 123;  // Inside the supported query layout, not CHECK_ATTR tail.
  attr.query.revision = 456;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), 0) << errno;
  attr.query.link_ids = 0;
  attr.query.revision = 0;

  attr.query.prog_attach_flags = 1;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EINVAL);

  attr.query.prog_attach_flags = 0;
  attr.query.attach_type = BPF_LSM_CGROUP;
  attr.query.query_flags = 0;
  uint32_t prog_id = 0;
  attr.query.prog_cnt = 1;
  attr.query.prog_ids = reinterpret_cast<uintptr_t>(&prog_id);
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EINVAL);

  attr.query.attach_type = BPF_TRACE_RAW_TP;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EINVAL);
  close(fd);
}

TEST(BpfSyscallAbi, ShortInputStillWritesFixedOutputFields) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  const int fd = open("/sys/fs/cgroup", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (fd < 0) GTEST_SKIP() << "cgroup2 mount unavailable";

  auto attr = InvalidDeviceQuery();
  attr.query.target_fd = fd;
  attr.query.query_flags = BPF_F_QUERY_EFFECTIVE;
  attr.query.attach_flags = 123;
  constexpr size_t kInputSize = offsetof(union bpf_attr, query.attach_flags);
  errno = 0;
  EXPECT_EQ(Query(&attr, kInputSize), 0) << errno;
  EXPECT_EQ(attr.query.attach_flags, 0u);

  // Place attach_flags in a writable page and prog_cnt in a read-only page.
  // Linux writes flags first, then reports EFAULT without rolling flags back.
  const long page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 0);
  auto* pages = static_cast<unsigned char*>(
      mmap(nullptr, 2 * page_size, PROT_READ | PROT_WRITE,
           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(pages, MAP_FAILED);
  ASSERT_EQ(mprotect(pages + page_size, page_size, PROT_READ), 0);
  auto* raw = pages + page_size - 20;
  uint32_t target = static_cast<uint32_t>(fd);
  uint32_t attach_type = BPF_CGROUP_DEVICE;
  uint32_t flags = 123;
  std::memcpy(raw, &target, sizeof(target));
  std::memcpy(raw + 4, &attach_type, sizeof(attach_type));
  std::memcpy(raw + 12, &flags, sizeof(flags));
  errno = 0;
  EXPECT_EQ(Query(raw, kInputSize), -1);
  EXPECT_EQ(errno, EFAULT);
  std::memcpy(&flags, raw + 12, sizeof(flags));
  EXPECT_EQ(flags, 0u);
  munmap(pages, 2 * page_size);
  close(fd);
}

TEST(BpfSyscallAbi, OtherCommandsNeverPanic) {
  union bpf_attr attr{};
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, 0x7fffffff, &attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EINVAL);
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, BPF_PROG_ATTACH, &attr, sizeof(attr)), -1);
  EXPECT_NE(errno, 0);
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, BPF_MAP_LOOKUP_BATCH, &attr, sizeof(attr)), -1);
  EXPECT_NE(errno, 0);
}

TEST(BpfSyscallAbi, DeletedCgroupDirectoryIsOffline) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  const std::string path = "/sys/fs/cgroup/dkc004-" + std::to_string(getpid());
  if (mkdir(path.c_str(), 0755) != 0) GTEST_SKIP() << "cannot create test cgroup";
  const int fd = open(path.c_str(), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  if (fd < 0) {
    rmdir(path.c_str());
    GTEST_SKIP() << "cannot open test cgroup";
  }
  if (rmdir(path.c_str()) != 0) {
    close(fd);
    GTEST_SKIP() << "cannot remove test cgroup";
  }
  auto attr = InvalidDeviceQuery();
  attr.query.target_fd = fd;
  errno = 0;
  EXPECT_EQ(Query(&attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, ENOENT);
  close(fd);
}

TEST(BpfSyscallAbi, ExistingMapCreateStillWorks) {
  union bpf_attr attr{};
  attr.map_type = BPF_MAP_TYPE_ARRAY;
  attr.key_size = sizeof(uint32_t);
  attr.value_size = sizeof(uint64_t);
  attr.max_entries = 1;
  const int fd = syscall(SYS_bpf, BPF_MAP_CREATE, &attr, sizeof(attr));
  if (fd < 0 && (errno == EPERM || errno == EACCES))
    GTEST_SKIP() << "BPF map creation disallowed by host policy";
  ASSERT_GE(fd, 0) << errno;
  close(fd);
}

TEST(BpfSyscallAbi, UnsupportedMapTypesReturnErrorsWithoutPanic) {
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, BPF_MAP_CREATE, nullptr, 0), -1);
  EXPECT_EQ(errno, EINVAL);

  union bpf_attr attr{};
  attr.map_type = BPF_MAP_TYPE_RINGBUF;
  // A zero max_entries is invalid on Linux and also reaches DragonOS's
  // currently unsupported map-type fallback.
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, BPF_MAP_CREATE, &attr, sizeof(attr)), -1);
  EXPECT_EQ(errno, EINVAL);
}

// Commands that use only the start of the attribute union check the rest of
// the first 144 bytes (the Linux 6.6 union) for zero with EINVAL; read_attr
// checks bytes from 144 on with E2BIG. Bytes past the size the caller passes
// are not read at all.
struct UnusedTailCase {
  const char* name;
  int cmd;
  size_t used_end;
  uint32_t first_word;  // an id or fd that does not exist
  int zero_tail_error;
};

void ExpectBpfError(int cmd, const unsigned char* attr, size_t size, int error, const char* what) {
  errno = 0;
  EXPECT_EQ(syscall(SYS_bpf, cmd, attr, size), -1) << what;
  EXPECT_EQ(errno, error) << what;
}

TEST(BpfSyscallAbi, UnusedAttributeBytesMustBeZero) {
  if (!HasNetAdmin()) GTEST_SKIP() << "CAP_NET_ADMIN required by Linux";
  if (geteuid() != 0) GTEST_SKIP() << "BPF_PROG_GET_FD_BY_ID requires CAP_SYS_ADMIN";
  const UnusedTailCase cases[] = {
      // prog_id is the last field Linux reads.
      {"BPF_PROG_GET_FD_BY_ID", BPF_PROG_GET_FD_BY_ID, 4, 0xfffffff0u, ENOENT},
      // info: bpf_fd, info_len, info.
      {"BPF_OBJ_GET_INFO_BY_FD", BPF_OBJ_GET_INFO_BY_FD, 16, 0xffffffffu, EBADF},
      // query: up to and including revision (offset 56).
      {"BPF_PROG_QUERY", BPF_PROG_QUERY, 64, 0xffffffffu, EBADF},
  };
  for (const auto& c : cases) {
    SCOPED_TRACE(c.name);
    std::array<unsigned char, 4096> attr{};
    std::memcpy(attr.data(), &c.first_word, sizeof(c.first_word));
    if (c.cmd == BPF_PROG_QUERY) {
      const uint32_t attach_type = BPF_CGROUP_DEVICE;
      std::memcpy(attr.data() + 4, &attach_type, sizeof(attach_type));
    }

    for (size_t size : {c.used_end, size_t{144}, size_t{145}, attr.size()}) {
      ExpectBpfError(c.cmd, attr.data(), size, c.zero_tail_error, "zero tail");
    }
    for (size_t offset : {c.used_end, size_t{143}}) {
      attr[offset] = 1;
      ExpectBpfError(c.cmd, attr.data(), 144, EINVAL, "non-zero byte below 144");
      ExpectBpfError(c.cmd, attr.data(), attr.size(), EINVAL, "non-zero byte below 144, long size");
      // A byte past the size passed is not part of the attribute.
      ExpectBpfError(c.cmd, attr.data(), offset, c.zero_tail_error, "non-zero byte past size");
      attr[offset] = 0;
    }
    for (size_t offset : {size_t{144}, size_t{151}, attr.size() - 1}) {
      attr[offset] = 1;
      ExpectBpfError(c.cmd, attr.data(), attr.size(), E2BIG, "non-zero byte from 144 on");
      ExpectBpfError(c.cmd, attr.data(), 144, c.zero_tail_error, "non-zero byte past 144-byte size");
      attr[offset] = 0;
    }
  }
}

}  // namespace

int main(int argc, char** argv) {
  ::testing::InitGoogleTest(&argc, argv);
  return RUN_ALL_TESTS();
}
