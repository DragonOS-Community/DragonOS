// Regression coverage for DKC-005.
//
// `BPF_PROG_LOAD` must apply the same instruction-layout and map-reference
// rules as Linux: a malformed `LD_DW_IMM` pair, an unknown opcode, an invalid
// map descriptor or an out-of-range direct value offset all have to fail with
// the Linux errno instead of publishing a program fd, and the program has to
// keep every map it references alive.
#include <gtest/gtest.h>

#include <fcntl.h>
#include <linux/bpf.h>
#include <linux/capability.h>
#include <sys/syscall.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>

#include <algorithm>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>

namespace {

// `ENOTSUPP` (524) is not in libc's errno list, so it is spelled out here.
constexpr int kEnotsupp = 524;
constexpr uint32_t kVarOffLimit = 1u << 29;

class ScopedFd {
 public:
  explicit ScopedFd(int fd = -1) : fd_(fd) {}
  ~ScopedFd() { Reset(); }
  ScopedFd(const ScopedFd&) = delete;
  ScopedFd& operator=(const ScopedFd&) = delete;
  ScopedFd(ScopedFd&& other) noexcept : fd_(other.fd_) { other.fd_ = -1; }
  ScopedFd& operator=(ScopedFd&& other) noexcept {
    Reset(other.fd_);
    other.fd_ = -1;
    return *this;
  }
  int get() const { return fd_; }
  void Reset(int fd = -1) {
    if (fd_ >= 0) close(fd_);
    fd_ = fd;
  }

 private:
  int fd_;
};

bool HasCapability(int capability) {
  __user_cap_header_struct header{};
  header.version = _LINUX_CAPABILITY_VERSION_3;
  __user_cap_data_struct data[2]{};
  if (syscall(SYS_capget, &header, data) != 0) return false;
  return (data[capability / 32].effective & (uint32_t{1} << (capability % 32))) != 0;
}

bool CanLoadBpfPrograms() {
  return HasCapability(CAP_BPF) || HasCapability(CAP_SYS_ADMIN) || HasCapability(CAP_NET_ADMIN);
}

bpf_insn Insn(uint8_t code, uint8_t dst, uint8_t src = 0, int16_t off = 0,
              int32_t imm = 0) {
  bpf_insn result{};
  result.code = code;
  result.dst_reg = dst;
  result.src_reg = src;
  result.off = off;
  result.imm = imm;
  return result;
}

// The first half of a pseudo `BPF_LD | BPF_IMM | BPF_DW` load.
bpf_insn LdDwImm(uint8_t src, int32_t imm, int16_t off = 0) {
  return Insn(BPF_LD | BPF_IMM | BPF_DW, 1, src, off, imm);
}

// The reserved second half of the same instruction.
bpf_insn LdDwImmHigh(int32_t imm) { return Insn(0, 0, 0, 0, imm); }

bpf_insn Exit() { return Insn(BPF_JMP | BPF_EXIT, 0); }

bpf_insn MovR0(int32_t imm) { return Insn(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, imm); }

int LoadNamedProgram(const char* name, const void* license) {
  const bpf_insn instructions[] = {MovR0(0), Exit()};
  union bpf_attr attr{};
  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.insn_cnt = 2;
  attr.insns = reinterpret_cast<uintptr_t>(instructions);
  attr.license = reinterpret_cast<uintptr_t>(license);
  if (name != nullptr) {
    std::memcpy(attr.prog_name, name, std::min(std::strlen(name) + 1, sizeof(attr.prog_name)));
  }
  return syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof(attr));
}

// A load result: the returned fd (or -1) and the errno the kernel reported.
class LoadedProgram {
 public:
  explicit LoadedProgram(std::vector<bpf_insn> instructions, uint32_t flags = 0) {
    static constexpr char kLicense[] = "GPL";
    union bpf_attr attr{};
    attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
    attr.prog_flags = flags;
    attr.insn_cnt = static_cast<uint32_t>(instructions.size());
    attr.insns = reinterpret_cast<uintptr_t>(instructions.data());
    attr.license = reinterpret_cast<uintptr_t>(kLicense);
    errno = 0;
    fd_ = static_cast<int>(syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof(attr)));
    err_ = errno;
  }
  ~LoadedProgram() {
    if (fd_ >= 0) close(fd_);
  }
  LoadedProgram(const LoadedProgram&) = delete;
  LoadedProgram& operator=(const LoadedProgram&) = delete;

  bool ok() const { return fd_ >= 0; }
  int fd() const { return fd_; }
  int err() const { return err_; }

 private:
  int fd_;
  int err_;
};

int CreateMap(uint32_t type, uint32_t key_size, uint32_t value_size, uint32_t max_entries) {
  union bpf_attr attr{};
  attr.map_type = type;
  attr.key_size = key_size;
  attr.value_size = value_size;
  attr.max_entries = max_entries;
  errno = 0;
  return static_cast<int>(syscall(SYS_bpf, BPF_MAP_CREATE, &attr, sizeof(attr)));
}

int CreateArrayMap(uint32_t value_size, uint32_t max_entries) {
  return CreateMap(BPF_MAP_TYPE_ARRAY, 4, value_size, max_entries);
}

int CreateHashMap(uint32_t value_size, uint32_t max_entries) {
  return CreateMap(BPF_MAP_TYPE_HASH, 4, value_size, max_entries);
}

// `BPF_PROG_LOAD` failure paths are expected; success paths need a live map.
class BpfProgLoadTest : public ::testing::Test {
 protected:
  void SetUp() override {
    if (!CanLoadBpfPrograms()) {
      GTEST_SKIP() << "BPF_PROG_LOAD requires CAP_BPF/CAP_SYS_ADMIN/CAP_NET_ADMIN";
    }
  }
};

// Linux returns the same errno from any kernel; the value is part of the ABI.
template <typename T>
void ExpectFailure(const T& result, int expected_errno) {
  EXPECT_FALSE(result.ok());
  EXPECT_EQ(result.err(), expected_errno);
}

TEST_F(BpfProgLoadTest, ProgramNameUsesLinuxIdentifierAlphabet) {
  for (const char* name : {"a_b.c1", "", "abcdefghijklmno"}) {
    ScopedFd fd(LoadNamedProgram(name, "GPL"));
    EXPECT_GE(fd.get(), 0) << name << " errno=" << errno;
  }
  for (const char* name : {"space name", "slash/name", "\xc3\xa9", "abcdefghijklmnop"}) {
    errno = 0;
    ScopedFd fd(LoadNamedProgram(name, "GPL"));
    EXPECT_EQ(fd.get(), -1) << name;
    EXPECT_EQ(errno, EINVAL) << name;
  }
}

TEST_F(BpfProgLoadTest, LicenseIsBoundedRawBytes) {
  const unsigned char license[] = {0xff, 0};
  ScopedFd raw(LoadNamedProgram(nullptr, license));
  EXPECT_GE(raw.get(), 0) << "errno=" << errno;
  errno = 0;
  ScopedFd invalid(LoadNamedProgram(nullptr, nullptr));
  EXPECT_EQ(invalid.get(), -1);
  EXPECT_EQ(errno, EFAULT);
}

TEST_F(BpfProgLoadTest, LicenseTruncatesBeforeInaccessiblePage) {
  const long page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 127);
  void* region = mmap(nullptr, static_cast<size_t>(page_size) * 2,
                      PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(region, MAP_FAILED);
  char* boundary = static_cast<char*>(region) + page_size;
  int protected_result = mprotect(boundary, static_cast<size_t>(page_size), PROT_NONE);
  if (protected_result == 0) {
    std::memset(boundary - 127, 'X', 127);
    ScopedFd truncated(LoadNamedProgram(nullptr, boundary - 127));
    EXPECT_GE(truncated.get(), 0) << "errno=" << errno;
    boundary[-1] = '\0';
    ScopedFd early_nul(LoadNamedProgram(nullptr, boundary - 1));
    EXPECT_GE(early_nul.get(), 0) << "errno=" << errno;
  }
  EXPECT_EQ(munmap(region, static_cast<size_t>(page_size) * 2), 0);
  ASSERT_EQ(protected_result, 0);
}

TEST_F(BpfProgLoadTest, DescriptorLimitFailureCanRetryAndRetireIdentity) {
  struct rlimit original {};
  ASSERT_EQ(getrlimit(RLIMIT_NOFILE, &original), 0);
  struct rlimit limited = original;
  limited.rlim_cur = 0;
  ASSERT_EQ(setrlimit(RLIMIT_NOFILE, &limited), 0);
  errno = 0;
  int fd = LoadNamedProgram("retry", "GPL");
  const int load_errno = errno;
  const int restored = setrlimit(RLIMIT_NOFILE, &original);
  ScopedFd unexpected(fd);
  ASSERT_EQ(restored, 0);
  EXPECT_EQ(fd, -1);
  EXPECT_EQ(load_errno, EMFILE);
  ScopedFd loaded(LoadNamedProgram("retry", "GPL"));
  ASSERT_GE(loaded.get(), 0) << "errno=" << errno;
  struct bpf_prog_info info {};
  union bpf_attr attr {};
  attr.info.bpf_fd = loaded.get();
  attr.info.info_len = sizeof(info);
  attr.info.info = reinterpret_cast<uintptr_t>(&info);
  ASSERT_EQ(syscall(SYS_bpf, BPF_OBJ_GET_INFO_BY_FD, &attr, sizeof(attr)), 0);
  ASSERT_GT(info.id, 0u);
  if (!HasCapability(CAP_SYS_ADMIN)) return;
  attr = {};
  attr.prog_id = info.id;
  ScopedFd observer(syscall(SYS_bpf, BPF_PROG_GET_FD_BY_ID, &attr, sizeof(attr)));
  ASSERT_GE(observer.get(), 0) << "errno=" << errno;
  loaded.Reset();
  ScopedFd second(syscall(SYS_bpf, BPF_PROG_GET_FD_BY_ID, &attr, sizeof(attr)));
  ASSERT_GE(second.get(), 0) << "errno=" << errno;
  second.Reset();
  observer.Reset();
  errno = 0;
  ScopedFd retired(syscall(SYS_bpf, BPF_PROG_GET_FD_BY_ID, &attr, sizeof(attr)));
  EXPECT_EQ(retired.get(), -1);
  EXPECT_EQ(errno, ENOENT);
}

TEST_F(BpfProgLoadTest, TrailingLdImm64FailsClosed) {
  // The original DKC-005 reproducer: a single half instruction used to walk
  // one slot past the end of the program.
  ExpectFailure(LoadedProgram({LdDwImm(0, 0)}), EINVAL);
  // A trailing half instruction after a valid one is equally malformed.
  ExpectFailure(LoadedProgram({MovR0(1), LdDwImm(0, 0x11223344)}), EINVAL);
}

TEST_F(BpfProgLoadTest, MalformedSecondSlotIsRejected) {
  ExpectFailure(LoadedProgram({LdDwImm(0, 0), Insn(0x95, 0), Exit()}), EINVAL);
  ExpectFailure(LoadedProgram({LdDwImm(0, 0), Insn(0, 1), Exit()}), EINVAL);
  ExpectFailure(LoadedProgram({LdDwImm(0, 0), Insn(0, 0, 1), Exit()}), EINVAL);
  ExpectFailure(LoadedProgram({LdDwImm(0, 0), Insn(0, 0, 0, 4), Exit()}), EINVAL);
  // A reserved offset in the first slot is invalid too (`check_ld_imm()`).
  ExpectFailure(LoadedProgram({LdDwImm(0, 0, 7), LdDwImmHigh(0), Exit()}), EINVAL);
}

#include "bpf_linux_basic.inc"
#include "bpf_linux_flow.inc"

TEST_F(BpfProgLoadTest, GenericImm64IsAccepted) {
  LoadedProgram program({LdDwImm(0, 0x11223344), LdDwImmHigh(0x55667788), MovR0(0), Exit()});
  EXPECT_TRUE(program.ok()) << "errno=" << program.err();
}

TEST_F(BpfProgLoadTest, UnknownPseudoRegisterIsRejected) {
  ExpectFailure(LoadedProgram({LdDwImm(7, 0), LdDwImmHigh(0), MovR0(0), Exit()}), EINVAL);
}

TEST_F(BpfProgLoadTest, UnknownOpcodesAreRejected) {
  // `0x00` is the cBPF `LD | IMM | W` form; eBPF only defines `DW`.
  ExpectFailure(LoadedProgram({Insn(0x00, 0), Exit()}), EINVAL);
  // `ST` without a memory-mode address is not an eBPF instruction.
  ExpectFailure(LoadedProgram({Insn(BPF_ST, 0), Exit()}), EINVAL);
}

TEST_F(BpfProgLoadTest, LdxReservedFieldsAreRejected) {
  // `LDX` with a non-zero immediate.
  ExpectFailure(LoadedProgram({Insn(BPF_LDX | BPF_MEM | BPF_W, 0, 0, 0, 1), MovR0(0), Exit()}),
                EINVAL);
  // `LDX` with a mode other than `MEM`/`MEMSX`.
  ExpectFailure(LoadedProgram({Insn(BPF_LDX | BPF_ABS | BPF_W, 0), MovR0(0), Exit()}), EINVAL);
  // The two legal forms are still accepted.
  LoadedProgram mem({Insn(BPF_LDX | BPF_MEM | BPF_W, 0, 1), MovR0(0), Exit()});
  EXPECT_TRUE(mem.ok()) << "errno=" << mem.err();
  LoadedProgram memsx({Insn(BPF_LDX | BPF_MEMSX | BPF_W, 0, 1), MovR0(0), Exit()});
  EXPECT_TRUE(memsx.ok()) << "errno=" << memsx.err();
}

TEST_F(BpfProgLoadTest, MapFdResolution) {
  ScopedFd map(CreateArrayMap(8, 1));
  ASSERT_GE(map.get(), 0) << "errno=" << errno;

  LoadedProgram good({LdDwImm(BPF_PSEUDO_MAP_FD, map.get()), LdDwImmHigh(0), MovR0(0), Exit()});
  EXPECT_TRUE(good.ok()) << "errno=" << good.err();

  // An unopened descriptor is reported before anything else.
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_FD, 0x7ffffff), LdDwImmHigh(0), MovR0(0), Exit()}),
                EBADF);

  // A descriptor that does not refer to a map.
  ScopedFd not_a_map(open("/dev/null", O_RDONLY | O_CLOEXEC));
  ASSERT_GE(not_a_map.get(), 0);
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_FD, not_a_map.get()), LdDwImmHigh(0), MovR0(0), Exit()}),
                EINVAL);

  // A non-zero high immediate is a malformed `MAP_FD` load, even for a good fd.
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_FD, map.get()), LdDwImmHigh(1), MovR0(0), Exit()}),
                EINVAL);
}

TEST_F(BpfProgLoadTest, MapValueOffsetBounds) {
  ScopedFd map(CreateArrayMap(7, 1));
  ASSERT_GE(map.get(), 0) << "errno=" << errno;

  auto load_with_offset = [&](int32_t offset) {
    return LoadedProgram(
        {LdDwImm(BPF_PSEUDO_MAP_VALUE, map.get()), LdDwImmHigh(offset), MovR0(0), Exit()});
  };

  EXPECT_TRUE(load_with_offset(0).ok());
  EXPECT_TRUE(load_with_offset(6).ok());
  // `value_size` is the unrounded request, not the slot-aligned element size.
  ExpectFailure(load_with_offset(7), EINVAL);
  ExpectFailure(load_with_offset(-1), EINVAL);
  ExpectFailure(load_with_offset(static_cast<int32_t>(kVarOffLimit)), EINVAL);
}

TEST_F(BpfProgLoadTest, GlobalDataProbeWritesWithinArrayValue) {
  // Aya probes global data support by writing to a direct array value.
  ScopedFd map(CreateArrayMap(32, 1));
  ASSERT_GE(map.get(), 0);
  auto store = [&](int16_t displacement) {
    return LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_VALUE, map.get()), LdDwImmHigh(16),
                          Insn(BPF_ST | BPF_MEM | BPF_DW, 1, 0, displacement, 42),
                          MovR0(0), Exit()});
  };
  EXPECT_TRUE(store(0).ok());
  EXPECT_TRUE(store(8).ok());
  ExpectFailure(store(16), EACCES);
}

TEST_F(BpfProgLoadTest, MapValueRequiresDirectValueSupport) {
  ScopedFd one_entry(CreateArrayMap(8, 1));
  ScopedFd two_entries(CreateArrayMap(8, 2));
  ScopedFd hash_one(CreateHashMap(8, 1));
  ScopedFd hash_two(CreateHashMap(8, 2));
  ASSERT_GE(one_entry.get(), 0);
  ASSERT_GE(two_entries.get(), 0);
  ASSERT_GE(hash_one.get(), 0);
  ASSERT_GE(hash_two.get(), 0);

  auto load_value = [&](int fd, int32_t offset) {
    return LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_VALUE, fd), LdDwImmHigh(offset), MovR0(0), Exit()});
  };

  EXPECT_TRUE(load_value(one_entry.get(), 0).ok());
  // Multi-entry arrays report `ENOTSUPP` before the offset is even looked at.
  ExpectFailure(load_value(two_entries.get(), 8), kEnotsupp);
  ExpectFailure(load_value(two_entries.get(), kVarOffLimit), EINVAL);
  // Hash maps have no direct value address at all, for any entry count.
  ExpectFailure(load_value(hash_one.get(), 0), EINVAL);
  ExpectFailure(load_value(hash_two.get(), 0), EINVAL);
}

TEST_F(BpfProgLoadTest, MapValueResolvesDescriptorBeforeOffset) {
  // Linux resolves the map descriptor first, so a bad fd wins over a bad
  // offset and the errno stays `EBADF`.
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_VALUE, 0x7ffffff), LdDwImmHigh(kVarOffLimit),
                               MovR0(0), Exit()}),
                EBADF);
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_VALUE, 0x7ffffff), LdDwImmHigh(5), MovR0(0), Exit()}),
                EBADF);
}

TEST_F(BpfProgLoadTest, ResolvesAllMapsBeforeCheckingImmediateOperands) {
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_FD, -1, 7), LdDwImmHigh(0),
                               MovR0(0), Exit()}),
                EBADF);
  ExpectFailure(LoadedProgram({LdDwImm(0, 1, 7), LdDwImmHigh(0),
                               LdDwImm(BPF_PSEUDO_MAP_FD, -1), LdDwImmHigh(0),
                               MovR0(0), Exit()}),
                EBADF);
}

TEST_F(BpfProgLoadTest, MapIdxWithoutFdArrayIsProtocolError) {
  ScopedFd map(CreateArrayMap(8, 1));
  ASSERT_GE(map.get(), 0);

  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_IDX, map.get()), LdDwImmHigh(0), MovR0(0), Exit()}),
                EPROTO);
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_IDX_VALUE, map.get()), LdDwImmHigh(0), MovR0(0), Exit()}),
                EPROTO);
  // A non-zero high immediate is malformed before the fd_array check.
  ExpectFailure(LoadedProgram({LdDwImm(BPF_PSEUDO_MAP_IDX, map.get()), LdDwImmHigh(5), MovR0(0), Exit()}),
                EINVAL);
}

TEST_F(BpfProgLoadTest, UsedMapsAreDeduplicatedAndBounded) {
  ScopedFd map(CreateArrayMap(8, 1));
  ASSERT_GE(map.get(), 0);

  std::vector<bpf_insn> twice;
  for (int i = 0; i < 2; i++) {
    twice.push_back(LdDwImm(BPF_PSEUDO_MAP_FD, map.get()));
    twice.push_back(LdDwImmHigh(0));
  }
  twice.push_back(MovR0(0));
  twice.push_back(Exit());
  LoadedProgram dedup(twice);
  EXPECT_TRUE(dedup.ok()) << "errno=" << dedup.err();

  for (int count : {64, 65}) {
    std::vector<ScopedFd> maps;
    std::vector<bpf_insn> program;
    for (int i = 0; i < count; i++) {
      ScopedFd fd(CreateArrayMap(8, 1));
      ASSERT_GE(fd.get(), 0) << "errno=" << errno;
      maps.push_back(std::move(fd));
      program.push_back(LdDwImm(BPF_PSEUDO_MAP_FD, maps.back().get()));
      program.push_back(LdDwImmHigh(0));
    }
    program.push_back(MovR0(0));
    program.push_back(Exit());

    LoadedProgram loaded(std::move(program));
    if (count == 64) {
      EXPECT_TRUE(loaded.ok()) << "errno=" << loaded.err();
    } else {
      // `MAX_USED_MAPS` is 64; the 65th distinct map is `E2BIG`.
      ExpectFailure(loaded, E2BIG);
    }
  }
}

TEST_F(BpfProgLoadTest, ArrayMapAllocationBounds) {
  // Linux `array_map_alloc_check()` caps `value_size` at `INT_MAX` with
  // `E2BIG`; a larger request must not be reported as an allocation failure.
  errno = 0;
  int fd = CreateArrayMap(0xffffffffu, 1);
  int err = errno;
  EXPECT_EQ(fd, -1);
  EXPECT_EQ(err, E2BIG);

  errno = 0;
  fd = CreateArrayMap(0x80000000u, 1);
  err = errno;
  EXPECT_EQ(fd, -1);
  EXPECT_EQ(err, E2BIG);

  // A request for 8 * UINT_MAX bytes is about 32 GiB, not a 64-bit
  // address-space overflow. Do not assert ENOMEM here: allocation failure
  // depends on the machine's available memory and accounting limits.
}

// As in Linux's prog_tests/verifier_log.c, compare truncation against the
// same kernel's full log. The diagnostic wording can vary between kernels.
struct LogResult {
  int error;
  uint32_t required;
};

constexpr uint32_t kUnwrittenSize = 0xaabbccdd;

LogResult LoadWithLog(uint32_t level, char* log, uint32_t size,
                      const std::vector<bpf_insn>& insns, size_t attr_size = 144) {
  union bpf_attr attr{};
  attr.prog_type = BPF_PROG_TYPE_SOCKET_FILTER;
  attr.insn_cnt = insns.size();
  attr.insns = reinterpret_cast<uintptr_t>(insns.data());
  attr.license = reinterpret_cast<uintptr_t>("GPL");
  attr.log_level = level;
  attr.log_buf = reinterpret_cast<uintptr_t>(log);
  attr.log_size = size;
  attr.log_true_size = kUnwrittenSize;
  ScopedFd fd(syscall(SYS_bpf, BPF_PROG_LOAD, &attr, attr_size));
  return {fd.get() < 0 ? errno : 0, attr.log_true_size};
}

TEST_F(BpfProgLoadTest, VerifiedInstructionsCountWideLoadsOnce) {
  const std::vector<bpf_insn> program = {LdDwImm(0, 42), LdDwImmHigh(0), MovR0(0), Exit()};
  LoadedProgram loaded(program);
  ASSERT_TRUE(loaded.ok()) << "errno=" << loaded.err();
  bpf_prog_info info{};
  union bpf_attr attr{};
  attr.info.bpf_fd = loaded.fd();
  attr.info.info_len = sizeof(info);
  attr.info.info = reinterpret_cast<uintptr_t>(&info);
  ASSERT_EQ(syscall(SYS_bpf, BPF_OBJ_GET_INFO_BY_FD, &attr, sizeof(attr)), 0)
      << "errno=" << errno;
  EXPECT_EQ(info.verified_insns, 3u);
  char log[1024]{};
  ASSERT_EQ(LoadWithLog(4, log, sizeof(log), program).error, 0);
  EXPECT_NE(std::strstr(log, "processed 3 insns"), nullptr);
}

TEST_F(BpfProgLoadTest, MapResolutionFailureProcessesNoInstructions) {
  const std::vector<bpf_insn> program = {
      MovR0(0), LdDwImm(BPF_PSEUDO_MAP_FD, -1), LdDwImmHigh(0), Exit()};
  char log[1024]{};
  ASSERT_EQ(LoadWithLog(4, log, sizeof(log), program).error, EBADF);
  EXPECT_NE(std::strstr(log, "processed 0 insns"), nullptr);
  EXPECT_NE(std::strstr(log, "stack depth 0"), nullptr);
}

TEST_F(BpfProgLoadTest, VerifierStatsIncludeStackDepth) {
  const std::vector<bpf_insn> program = {
      Insn(BPF_ST | BPF_MEM | BPF_DW, 10, 0, -16, 1),
      Insn(BPF_LDX | BPF_MEM | BPF_DW, 0, 10, -16), Exit()};
  char log[1024]{};
  ASSERT_EQ(LoadWithLog(4, log, sizeof(log), program).error, 0);
  EXPECT_NE(std::strstr(log, "stack depth 16"), nullptr);
}

TEST_F(BpfProgLoadTest, VerifierLogPreservesPrefixOrSuffix) {
  constexpr uint32_t kFixed = 8;
  const std::vector<bpf_insn> program = {MovR0(1), Exit()};
  char full[1024];
  for (uint32_t level : {1u, 2u}) {
    const auto result = LoadWithLog(level, full, sizeof(full), program);
    ASSERT_EQ(result.error, 0);
    ASSERT_GT(result.required, 25u);
    ASSERT_LE(result.required, sizeof(full));
    ASSERT_EQ(strnlen(full, sizeof(full)) + 1, result.required);
    EXPECT_NE(std::strstr(full, "processed 2 insns"), nullptr);
    for (uint32_t mode : {level, level | kFixed}) {
      const auto query = LoadWithLog(mode, nullptr, 0, program);
      EXPECT_EQ(query.error, 0);
      EXPECT_EQ(query.required, result.required);
      for (uint32_t size : {1u, 25u, result.required - 1, result.required}) {
        SCOPED_TRACE(::testing::Message() << "mode=" << mode << " size=" << size);
        char buffer[sizeof(full) + 1];
        std::memset(buffer, 'Z', sizeof(buffer));
        const auto actual = LoadWithLog(mode, buffer, size, program);
        EXPECT_EQ(actual.error, size < result.required ? ENOSPC : 0);
        EXPECT_EQ(actual.required, result.required);
        const char* expected = full + ((mode & kFixed) ? 0 : result.required - size);
        EXPECT_EQ(std::memcmp(buffer, expected, size - 1), 0);
        EXPECT_EQ(buffer[size - 1], '\0');
        EXPECT_EQ(buffer[size], 'Z');
      }
    }
  }
}

TEST_F(BpfProgLoadTest, VerifierLogRetainsPeakAcrossTraceResetAndWrap) {
  std::vector<bpf_insn> program(128, MovR0(1));
  program.push_back(Exit());
  for (uint32_t level : {1u, 2u}) {
    SCOPED_TRACE(level);
    const auto query = LoadWithLog(level, nullptr, 0, program);
    ASSERT_EQ(query.error, 0);
    ASSERT_GT(query.required, 513u);
    ASSERT_LT(query.required, 64u * 1024u);
    std::vector<char> full(query.required, 'Z');
    const auto exact = LoadWithLog(level, full.data(), full.size(), program);
    ASSERT_EQ(exact.error, 0);
    ASSERT_EQ(exact.required, query.required);
    const size_t visible = strnlen(full.data(), full.size()) + 1;
    // Level one discards the successful trace but reports its high-water mark.
    if (level == 1) {
      ASSERT_LT(visible, query.required);
      EXPECT_NE(std::strstr(full.data(), "processed 129 insns"), nullptr);
    } else {
      ASSERT_EQ(visible, query.required);
      char tail[514];
      std::memset(tail, 'Z', sizeof(tail));
      const auto short_log = LoadWithLog(level, tail, 513, program);
      EXPECT_EQ(short_log.error, ENOSPC);
      EXPECT_EQ(short_log.required, query.required);
      EXPECT_EQ(std::memcmp(tail, full.data() + full.size() - 513, 513), 0);
      EXPECT_EQ(tail[513], 'Z');
    }
    const auto short_by_one = LoadWithLog(level, full.data(), full.size() - 1, program);
    EXPECT_EQ(short_by_one.error, ENOSPC);
    EXPECT_EQ(short_by_one.required, query.required);
  }
}

TEST_F(BpfProgLoadTest, VerifierLogReportsFailureAndTruncation) {
  const std::vector<bpf_insn> program = {MovR0(1), Insn(0, 0), Exit()};
  char buffer[1024]{};
  const auto failure = LoadWithLog(2, buffer, sizeof(buffer), program);
  ASSERT_EQ(failure.error, EINVAL);
  ASSERT_LT(strnlen(buffer, sizeof(buffer)), sizeof(buffer));
  EXPECT_NE(std::strstr(buffer, "unknown opcode 00"), nullptr);
  const auto truncated = LoadWithLog(2, buffer, 1, program);
  EXPECT_EQ(truncated.error, ENOSPC);
  EXPECT_EQ(truncated.required, failure.required);
}

TEST_F(BpfProgLoadTest, VerifierLogChecksParametersAndAttributeSize) {
  const std::vector<bpf_insn> program = {MovR0(1), Exit()};
  char buffer[1024]{};
  EXPECT_EQ(LoadWithLog(0, nullptr, 0, program).required, 0u);
  const auto short_attr = LoadWithLog(2, buffer, sizeof(buffer), program, 143);
  EXPECT_EQ(short_attr.error, 0);
  EXPECT_EQ(short_attr.required, kUnwrittenSize);
  EXPECT_NE(buffer[0], '\0');
  EXPECT_EQ(LoadWithLog(16, nullptr, 0, program).error, EINVAL);
  EXPECT_EQ(LoadWithLog(1, nullptr, 1, program).error, EINVAL);
  EXPECT_EQ(LoadWithLog(1, buffer, 0, program).error, EINVAL);
  EXPECT_EQ(LoadWithLog(0, buffer, sizeof(buffer), program).error, EINVAL);
  EXPECT_EQ(LoadWithLog(1, buffer, 1u << 30, program).error, EINVAL);

  const long page_size = sysconf(_SC_PAGESIZE);
  ASSERT_GT(page_size, 0);
  auto* ro = static_cast<char*>(mmap(nullptr, page_size, PROT_READ,
                                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
  ASSERT_NE(ro, MAP_FAILED);
  const auto fault = LoadWithLog(2, ro, 1, program);
  EXPECT_EQ(fault.error, EFAULT);
  EXPECT_NE(fault.required, kUnwrittenSize);
  munmap(ro, page_size);
}

TEST_F(BpfProgLoadTest, MapOwnershipAndVerifierRollback) {
  // F_GETFD on the program cannot observe map ownership. The kernel selftest
  // uses Weak references and an isolated descriptor table to check the real
  // relocation path, deduplication, descriptor close and verifier rollback.
  ScopedFd report_fd(open("/sys/kernel/debug/bpf/map_lifetime_selftest", O_RDONLY | O_CLOEXEC));
  if (report_fd.get() < 0 && errno == ENOENT) {
    GTEST_SKIP() << "DragonOS map ownership diagnostic is not available";
  }
  ASSERT_GE(report_fd.get(), 0) << "errno=" << errno;
  std::string report;
  char buffer[64];
  for (;;) {
    ssize_t count = read(report_fd.get(), buffer, sizeof(buffer));
    if (count < 0 && errno == EINTR) continue;
    ASSERT_GE(count, 0) << "errno=" << errno;
    if (count == 0) break;
    report.append(buffer, static_cast<size_t>(count));
    ASSERT_LE(report.size(), 4096u);
  }
  EXPECT_NE(report.find("status=ok failures=0\n"), std::string::npos) << report;
  for (const char* name : {"map_fd_ownership", "map_value_ownership",
                           "map_fd_rollback", "map_value_rollback"}) {
    EXPECT_NE(report.find(std::string(name) + "=ok\n"), std::string::npos) << report;
  }
}

}  // namespace

int main(int argc, char** argv) {
  ::testing::InitGoogleTest(&argc, argv);
  return RUN_ALL_TESTS();
}
