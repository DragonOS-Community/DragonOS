#include <gtest/gtest.h>

#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/statfs.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include <cerrno>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <string>

#include "rseq_test_support.h"

namespace {
constexpr size_t kMiB = 1024 * 1024;
constexpr size_t kExecArgBytes = 96 * 1024;

uint64_t MemTotalKiB() {
  std::ifstream input("/proc/meminfo");
  std::string key, unit;
  uint64_t value;
  while (input >> key >> value >> unit) {
    if (key == "MemTotal:" && unit == "kB") return value;
  }
  return 0;
}

// Keep this capacity workload unchanged between baseline and fixed kernels.
// Dirty mode additionally exercises writeback progress before physical retry.
int ExerciseReclaim(int fd, bool dirty, bool syscall_io, bool small_guest) {
  const size_t file_bytes = (syscall_io ? 128 : small_guest ? 160 : 192) * kMiB;
  const size_t anonymous_bytes = (small_guest ? 320 : 700) * kMiB;
#if defined(__x86_64__)
  // Use a dedicated COW page even on libc builds without automatic rseq.
  const volatile RseqAbi* rseq = small_guest ? RegisterPrivateRseq() : nullptr;
  if (small_guest && !rseq) return 40;
#endif
  if (ftruncate(fd, file_bytes) != 0) return 10;
  if (syscall_io) {
    // Materialize extents before pressure so this regression measures cache
    // admission rather than per-block sparse-growth metadata transactions.
    // The pressure phase must still allocate cache pages for these extents.
    {
      unsigned char initial[64 * 1024] = {};
      for (size_t offset = 0; offset < file_bytes; offset += sizeof(initial)) {
        if (pwrite(fd, initial, sizeof(initial), offset) != sizeof(initial))
          return 29;
      }
      if (fsync(fd) != 0) return 30;
      if (posix_fadvise(fd, 0, file_bytes, POSIX_FADV_DONTNEED) != 0) return 31;
    }
    fprintf(stderr, "file reclaim preparation complete\n");
    // Keep anonymous memory resident while the backing cache competes for
    // frames. Unlike the mmap tests below, every new file page is allocated
    // by pread/pwrite, outside the user page-fault recovery path.
    void* anonymous = mmap(nullptr, anonymous_bytes, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (anonymous == MAP_FAILED) return 20;
    auto* resident = static_cast<volatile unsigned char*>(anonymous);
    for (size_t offset = 0; offset < anonymous_bytes; offset += 4096)
      resident[offset] = 37;
    unsigned char buffer[4096];
    for (size_t offset = 0; offset < file_bytes; offset += sizeof(buffer)) {
      const unsigned char pattern =
          static_cast<unsigned char>(offset / sizeof(buffer));
      memset(buffer, pattern, sizeof(buffer));
      const ssize_t written = pwrite(fd, buffer, sizeof(buffer), offset);
      if (written != sizeof(buffer)) {
        const int error = written < 0 ? errno : 0;
        fprintf(stderr, "pwrite offset=%zu result=%zd errno=%d\n",
                offset, written, error);
        return 21;
      }
    }
    fprintf(stderr, "file reclaim write complete\n");
    if (fsync(fd) != 0) {
      fprintf(stderr, "fsync errno=%d\n", errno);
      return 22;
    }
    fprintf(stderr, "file reclaim fsync complete\n");
    // Exercise short thread lifetimes while anonymous memory remains
    // resident and the file cache has just been populated. This covers
    // usability under pressure, not deterministic stack fragmentation.
    for (unsigned int attempt = 0; attempt < 4; ++attempt) {
      pthread_t thread;
      int error = pthread_create(
          &thread, nullptr, [](void* value) -> void* { return value; }, buffer);
      if (error != 0) {
        fprintf(stderr, "pthread_create attempt=%u error=%d\n", attempt, error);
        return 27;
      }
      void* returned = nullptr;
      error = pthread_join(thread, &returned);
      if (error != 0 || returned != buffer) {
        fprintf(stderr, "pthread_join attempt=%u error=%d value_matches=%d\n",
                attempt, error, returned == buffer);
        return 28;
      }
    }
    fprintf(stderr, "file reclaim threads complete\n");
    for (size_t end = file_bytes; end != 0; end -= sizeof(buffer)) {
      const size_t offset = end - sizeof(buffer);
      const unsigned char pattern =
          static_cast<unsigned char>(offset / sizeof(buffer));
      const ssize_t read = pread(fd, buffer, sizeof(buffer), offset);
      if (read != sizeof(buffer)) {
        const int error = read < 0 ? errno : 0;
        fprintf(stderr, "pread offset=%zu result=%zd errno=%d\n",
                offset, read, error);
        return 23;
      }
      for (unsigned char value : buffer) {
        if (value != pattern) return 24;
      }
    }
    fprintf(stderr, "file reclaim read complete\n");
    for (size_t offset = 0; offset < anonymous_bytes; offset += 4096) {
      if (resident[offset] != 37) return 25;
    }
    return munmap(anonymous, anonymous_bytes) == 0 ? 0 : 26;
  }
  void* file = mmap(nullptr, file_bytes, PROT_READ | (dirty ? PROT_WRITE : 0),
                    MAP_SHARED, fd, 0);
  if (file == MAP_FAILED) return 11;
  auto* bytes = static_cast<volatile unsigned char*>(file);
  for (size_t offset = 0; offset < file_bytes; offset += 4096) {
    if (bytes[offset] != 0) return 12;
    if (dirty) bytes[offset] = 53;
  }
  if (munmap(file, file_bytes) != 0) return 13;
  void* anonymous = mmap(nullptr, anonymous_bytes, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (anonymous == MAP_FAILED) return 14;
  bytes = static_cast<volatile unsigned char*>(anonymous);
  for (size_t offset = 0; offset < anonymous_bytes; offset += 4096)
    bytes[offset] = 37;
  for (size_t offset = 0; offset < anonymous_bytes; offset += 4096) {
    if (bytes[offset] != 37) return 15;
  }
  if (!dirty) {
    // Fork before unmapping the writable working set. Forking only after
    // reclaim misses allocations proportional to the number of COW PTEs.
    // Reuse the resident mapping for an argument spanning multiple stack pages.
    char* arg = static_cast<char*>(anonymous) + 1;
    if (small_guest) {
      memset(arg, 'x', kExecArgBytes);
      arg[kExecArgBytes] = '\0';
    }
    const pid_t child = fork();
    if (child == 0) {
#if defined(__x86_64__)
      if (rseq && rseq->cpu_id == UINT32_MAX) _exit(41);
#endif
      bytes[0] = 91;
      if (bytes[0] != 91) _exit(35);
      if (small_guest) {
        // Keep the parent resident through ELF tail COW and lazy stack faults.
        execl("/proc/self/exe", "global_reclaim_test", "--check-exec-arg",
              arg, arg, arg, nullptr);
        perror("exec under pressure");
        _exit(42);
      }
      _exit(0);
    }
    if (child < 0) {
      // The 320 MiB fixture leaves enough reclaimable cache for this fork.
      // The larger working set may exhaust resources before publication.
      if (small_guest || errno != ENOMEM) return 36;
    } else {
      int status = 0;
      if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
          WEXITSTATUS(status) != 0) {
        fprintf(stderr, "child under pressure failed: status=%d\n", status);
        return 37;
      }
    }
    // The parent must retain its data and be writable after either outcome.
    if (bytes[0] != 37) return 38;
    bytes[0] = 53;
    if (bytes[0] != 53) return 39;
  }
  if (munmap(anonymous, anonymous_bytes) != 0) return 16;
  if (dirty) {
    if (fsync(fd) != 0) return 17;
    unsigned char value = 0;
    for (size_t offset = 0; offset < file_bytes; offset += 4096) {
      if (pread(fd, &value, 1, offset) != 1 || value != 53) return 18;
    }
  }
  return 0;
}

uint64_t Vmstat(const char* field) {
  std::ifstream input("/proc/vmstat");
  std::string key;
  uint64_t value;
  while (input >> key >> value) {
    if (key == field) return value;
  }
  ADD_FAILURE() << field << " counter missing from /proc/vmstat";
  return UINT64_MAX;
}

bool WriteText(const std::string& path, const std::string& value) {
  int fd = open(path.c_str(), O_WRONLY);
  if (fd < 0) return false;
  const bool written = write(fd, value.data(), value.size()) ==
                       static_cast<ssize_t>(value.size());
  const bool closed = close(fd) == 0;
  return written && closed;
}

void CheckReclaim(bool dirty, bool protect_low = false, bool syscall_io = false) {
  // Run only at the calibrated capacities. Larger guests
  // would pass without entering physical reclaim and provide false coverage.
  const uint64_t total = MemTotalKiB();
  ASSERT_NE(total, 0u);
  const bool small_guest = !dirty && !protect_low && !syscall_io &&
                           total >= 448 * 1024 && total <= 512 * 1024;
  if (!small_guest && (total < 960 * 1024 || total > 1024 * 1024))
    GTEST_SKIP() << "requires a 1 GiB guest or 512 MiB for clean cache";
  const char* directory = getenv("DUNITEST_MEMORY_FILE_DIR");
  if (directory == nullptr || directory[0] == '\0') directory = "/var/tmp";
  std::string path = std::string(directory) + "/global-reclaim-XXXXXX";
  int fd = mkstemp(path.data());
  ASSERT_GE(fd, 0);
  struct statfs fs;
  int stat_result = fstatfs(fd, &fs);
  if (stat_result != 0) {
    const int error = errno;
    close(fd);
    unlink(path.c_str());
    FAIL() << "fstatfs failed: " << error;
  }
  // Keep an ordinary filesystem cache; tmpfs data cannot be discarded.
  if (fs.f_type != 0xef53) {
    close(fd);
    unlink(path.c_str());
    GTEST_SKIP() << "requires ext4 scratch storage";
  }
  std::string group;
  bool enabled_memory = false;
  if (protect_low) {
    std::ifstream controllers("/sys/fs/cgroup/cgroup.subtree_control");
    std::string controller;
    bool has_memory = false;
    while (controllers >> controller) has_memory |= controller == "memory";
    enabled_memory = !has_memory;
    group = "/sys/fs/cgroup/global-reclaim-" + std::to_string(getpid());
    const bool prepared = (!enabled_memory ||
                           WriteText("/sys/fs/cgroup/cgroup.subtree_control", "+memory")) &&
                          mkdir(group.c_str(), 0755) == 0 &&
                          WriteText(group + "/memory.low", "1G");
    if (!prepared) {
      rmdir(group.c_str());
      if (enabled_memory) WriteText("/sys/fs/cgroup/cgroup.subtree_control", "-memory");
      close(fd);
      unlink(path.c_str());
      FAIL() << "cannot prepare memory.low cgroup: " << errno;
    }
  }
  const uint64_t before = Vmstat("oom_kill");
  pid_t child = fork();
  if (child == 0) {
    if (protect_low && !WriteText(group + "/cgroup.procs", std::to_string(getpid())))
      _exit(19);
    const int result = ExerciseReclaim(fd, dirty, syscall_io, small_guest);
    if (result != 0) _exit(result);

    // Check the first fork in the process that released the pressure.
    // Retrying or starting a fresh test process could hide a recovery failure.
    const pid_t probe = fork();
    if (probe < 0) {
      perror("fork after reclaim");
      _exit(32);
    }
    if (probe == 0) _exit(42);

    int status = 0;
    pid_t waited;
    do {
      waited = waitpid(probe, &status, 0);
    } while (waited < 0 && errno == EINTR);
    if (waited != probe) {
      perror("waitpid after reclaim");
      _exit(33);
    }
    _exit(WIFEXITED(status) && WEXITSTATUS(status) == 42 ? 0 : 34);
  }
  if (child < 0) {
    close(fd);
    unlink(path.c_str());
    if (protect_low) rmdir(group.c_str());
    if (enabled_memory) WriteText("/sys/fs/cgroup/cgroup.subtree_control", "-memory");
    FAIL() << "fork failed: " << errno;
  }
  int status = 0;
  pid_t result = 0;
  // The syscall case includes extent preparation and two full syncs. This is
  // its whole-test budget, independent of the kernel's physical retry bound.
  const int timeout_seconds = syscall_io ? 300 : 120;
  const auto deadline = std::chrono::steady_clock::now() +
                        std::chrono::seconds(timeout_seconds);
  while (result == 0 && std::chrono::steady_clock::now() < deadline) {
    result = waitpid(child, &status, WNOHANG);
    if (result < 0 && errno == EINTR) result = 0;
    if (result == 0) usleep(10000);
  }
  if (result != child) {
    kill(child, SIGKILL);
    while (waitpid(child, &status, 0) < 0 && errno == EINTR) {}
  }
  close(fd);
  unlink(path.c_str());
  if (protect_low) {
    std::ifstream events(group + "/memory.events");
    std::string event;
    uint64_t count = 0, low = 0;
    while (events >> event >> count) {
      if (event == "low") low = count;
    }
    EXPECT_GT(low, 0u) << "must exercise low-protection fallback";
    events.close();
    EXPECT_EQ(rmdir(group.c_str()), 0) << errno;
    if (enabled_memory) {
      EXPECT_TRUE(WriteText("/sys/fs/cgroup/cgroup.subtree_control", "-memory"));
    }
  }
  ASSERT_EQ(result, child) << "reclaim child failed to finish within "
                           << timeout_seconds << "s";
  ASSERT_TRUE(WIFEXITED(status)) << "unexpected signal: " << status;
  EXPECT_EQ(WEXITSTATUS(status), 0);
  EXPECT_EQ(Vmstat("oom_kill"), before) << "reclaimable cache must not cause an OOM kill";
}

TEST(GlobalReclaim, CleanCacheRemainsReclaimableWhenPreparationCannotAllocate) {
  CheckReclaim(false);
}

TEST(GlobalReclaim, DirtyCacheMakesProgressBeforeGlobalOom) {
  CheckReclaim(true);
}
TEST(GlobalReclaim, FileSyscallAllocationsRecoverUnderGlobalPressure) {
  // 128 MiB crosses the reproduced file-allocation failure point while
  // keeping this syscall regression bounded. The separate 192 MiB mmap
  // cases above exercise the larger reclaim inventory.
  CheckReclaim(false, false, true);
}
TEST(GlobalReclaim, GlobalPressureCanBreachLowAcrossBoundedScanBatches) {
  // 192 MiB is 49,152 pages, well beyond one 4,096-candidate scan.
  // memory.low must yield under global pressure; memory.min remains hard.
  CheckReclaim(false, true);
}

// This working set exceeds the background threshold without requiring
// direct reclaim. Check progress before issuing any durability request.
TEST(GlobalReclaim, BufferedWritesStartBackgroundWriteback) {
  const uint64_t total = MemTotalKiB();
  if (total < 960 * 1024 || total > 1024 * 1024)
    GTEST_SKIP() << "requires a 1 GiB guest";
  const char* directory = getenv("DUNITEST_MEMORY_FILE_DIR");
  if (!directory || !*directory) directory = "/var/tmp";
  struct statfs fs;
  ASSERT_EQ(0, statfs(directory, &fs));
  if (fs.f_type != 0xef53) GTEST_SKIP() << "requires ext4 scratch storage";

  std::string path = std::string(directory) + "/dirty-balance-XXXXXX";
  const int fd = mkstemp(path.data());
  ASSERT_GE(fd, 0);
  constexpr size_t resident = 600 * kMiB;
  void* mapping = mmap(nullptr, resident, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (mapping == MAP_FAILED) {
    close(fd);
    unlink(path.c_str());
    FAIL() << "cannot reserve anonymous working set";
  }
  for (size_t i = 0; i < resident; i += 4096)
    static_cast<volatile char*>(mapping)[i] = 1;
  const uint64_t background = Vmstat("nr_dirty_background_threshold");
  const uint64_t limit = Vmstat("nr_dirty_threshold");
  EXPECT_GT(background, 0u);
  EXPECT_LT(background, limit);
  // A single call must give writeback a chance before syscall exit.
  constexpr size_t bytes = 128 * kMiB;
  const ssize_t written = write(fd, mapping, bytes);
  EXPECT_EQ(static_cast<ssize_t>(bytes), written) << strerror(errno);
  const uint64_t pending = Vmstat("nr_dirty") + Vmstat("nr_writeback");
  EXPECT_LT(pending, bytes / 4096);
  EXPECT_LE(pending, limit + background / 2);
  EXPECT_EQ(0, munmap(mapping, resident));
  EXPECT_EQ(0, fsync(fd));
  EXPECT_EQ(0, close(fd));
  EXPECT_EQ(0, unlink(path.c_str()));
}

// Repeated inode growth forces journal checkpoints while dirty file pages
// compete with resident anonymous memory. A foreground ENOMEM is recoverable.
TEST(GlobalReclaim, Ext4JournalRemainsWritableAfterPressure) {
  const uint64_t total = MemTotalKiB();
  ASSERT_NE(total, 0u);
  if (total < 960 * 1024 || total > 1024 * 1024)
    GTEST_SKIP() << "requires a 1 GiB guest";
  const char* directory = getenv("DUNITEST_MEMORY_FILE_DIR");
  if (!directory || !*directory) directory = "/var/tmp";
  struct statfs fs;
  ASSERT_EQ(0, statfs(directory, &fs));
  if (fs.f_type != 0xef53) GTEST_SKIP() << "requires ext4 scratch storage";
  std::string path = std::string(directory) + "/journal-reclaim-XXXXXX";
  auto file = [&](int i) { return path + "/" + std::to_string(i); };

  constexpr size_t resident = 700 * kMiB;
  void* mapping = mmap(nullptr, resident, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  ASSERT_NE(MAP_FAILED, mapping);
  if (!mkdtemp(path.data())) {
    munmap(mapping, resident);
    FAIL() << "cannot create scratch directory";
  }
  for (size_t i = 0; i < resident; i += 4096)
    static_cast<volatile char*>(mapping)[i] = 1;

  char block[4096] = {1};
  int created = 0;
  int error = 0;
  while (created < 256 && !error) {
    const int fd = open(file(created).c_str(), O_CREAT | O_EXCL | O_WRONLY, 0600);
    if (fd < 0) {
      error = errno;
      break;
    }
    ++created;
    for (size_t off = 0; off < kMiB; off += sizeof(block)) {
      const ssize_t n = write(fd, block, sizeof(block));
      if (n != sizeof(block)) {
        error = n < 0 ? errno : EIO;
        break;
      }
    }
    if (close(fd) && !error) error = errno;
  }
  EXPECT_EQ(0, munmap(mapping, resident));
  EXPECT_TRUE(!error || error == ENOMEM) << strerror(error);
  EXPECT_GT(created, 0);

  // A failed attempt to start background writeback must not leave a
  // historical mapping error on files whose dirty pages can still drain.
  sync();
  for (int i = 0; i < created; ++i) {
    const int existing = open(file(i).c_str(), O_RDWR);
    if (existing < 0) {
      ADD_FAILURE() << "reopen " << i << ": " << strerror(errno);
      break;
    }
    const int sync_error = fsync(existing) == 0 ? 0 : errno;
    EXPECT_EQ(0, close(existing));
    if (sync_error) {
      ADD_FAILURE() << "first fsync " << i << ": " << strerror(sync_error);
      break;
    }
  }

  const std::string probe = path + "/probe";
  const int fd = open(probe.c_str(), O_CREAT | O_EXCL | O_RDWR, 0600);
  EXPECT_GE(fd, 0) << strerror(errno);
  if (fd >= 0) {
    EXPECT_EQ(1, write(fd, "x", 1));
    EXPECT_EQ(0, fsync(fd)) << strerror(errno);
    char value = 0;
    EXPECT_EQ(1, pread(fd, &value, 1, 0));
    EXPECT_EQ('x', value);
    EXPECT_EQ(0, close(fd));
    EXPECT_EQ(0, unlink(probe.c_str()));
  }
  for (int i = 0; i < created; ++i) {
    if (unlink(file(i).c_str())) {
      ADD_FAILURE() << "cleanup: " << strerror(errno);
      break;
    }
  }
  EXPECT_EQ(0, rmdir(path.c_str()));
}

}  // namespace

int main(int argc, char** argv) {
  if (argc >= 2 && strcmp(argv[1], "--check-exec-arg") == 0) {
    if (argc != 5) return 43;
    for (int i = 2; i < argc; ++i) {
      if (strlen(argv[i]) != kExecArgBytes || strspn(argv[i], "x") != kExecArgBytes)
        return 44;
    }
    return 0;
  }
  ::testing::InitGoogleTest(&argc, argv);
  return RUN_ALL_TESTS();
}
