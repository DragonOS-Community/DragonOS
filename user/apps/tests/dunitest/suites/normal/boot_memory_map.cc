#include <gtest/gtest.h>

#include <dirent.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#include <algorithm>
#include <cstdint>
#include <fstream>
#include <string>
#include <vector>

namespace {

// Before the memory manager is up, the kernel maps physical memory with page
// tables taken from a small static pool (mm/no_init.rs) and reads the firmware
// memory map through early I/O mappings that use the same pool. Nothing after
// boot calls that code again, so these cases check what it left behind: the
// firmware memory map is exported intact, the kernel's memory total fits in it,
// and memory handed out to user space can be written and read back.

constexpr const char* kMemmapDir = "/sys/firmware/memmap";

struct Range {
    uint64_t start;
    uint64_t end;
    std::string type;
};

bool ReadLine(const std::string& path, std::string* line) {
    std::ifstream in(path);
    return static_cast<bool>(std::getline(in, *line));
}

std::vector<Range> ReadMemmap() {
    std::vector<Range> ranges;
    DIR* dir = opendir(kMemmapDir);
    if (dir == nullptr) {
        return ranges;
    }
    while (dirent* entry = readdir(dir)) {
        if (entry->d_name[0] == '.') {
            continue;
        }
        const std::string base = std::string(kMemmapDir) + "/" + entry->d_name;
        std::string start, end, type;
        EXPECT_TRUE(ReadLine(base + "/start", &start)) << base;
        EXPECT_TRUE(ReadLine(base + "/end", &end)) << base;
        EXPECT_TRUE(ReadLine(base + "/type", &type)) << base;
        ranges.push_back({strtoull(start.c_str(), nullptr, 0), strtoull(end.c_str(), nullptr, 0), type});
    }
    closedir(dir);
    std::sort(ranges.begin(), ranges.end(), [](const Range& a, const Range& b) { return a.start < b.start; });
    return ranges;
}

uint64_t MeminfoKiB(const char* key) {
    std::ifstream in("/proc/meminfo");
    std::string name;
    uint64_t value = 0;
    std::string unit;
    while (in >> name >> value) {
        std::getline(in, unit);
        if (name == std::string(key) + ":") {
            return value;
        }
    }
    return 0;
}

TEST(BootMemoryMap, FirmwareMapIsExportedIntact) {
    if (access(kMemmapDir, F_OK) != 0) {
        GTEST_SKIP() << kMemmapDir << " is not provided on this platform";
    }
    const std::vector<Range> ranges = ReadMemmap();
    ASSERT_FALSE(ranges.empty());
    uint64_t ram = 0;
    for (size_t i = 0; i < ranges.size(); ++i) {
        SCOPED_TRACE(i);
        EXPECT_LT(ranges[i].start, ranges[i].end);
        EXPECT_TRUE(ranges[i].type == "System RAM" || ranges[i].type == "Reserved" ||
                    ranges[i].type == "ACPI Tables" || ranges[i].type == "ACPI Non-volatile Storage" ||
                    ranges[i].type == "Unusable memory" || ranges[i].type == "Persistent Memory" ||
                    ranges[i].type == "Unknown E820 type")
            << ranges[i].type;
        if (i > 0) {
            EXPECT_LE(ranges[i - 1].end, ranges[i].start + 1) << "ranges overlap";
        }
        if (ranges[i].type == "System RAM") {
            ram += ranges[i].end - ranges[i].start;
        }
    }
    ASSERT_GT(ram, 0u);
    const uint64_t total = MeminfoKiB("MemTotal") * 1024;
    EXPECT_GT(total, 0u);
    // One extra page per range covers both end conventions (inclusive, exclusive).
    EXPECT_LE(total, ram + ranges.size() * 4096);
}

TEST(BootMemoryMap, UserMemoryCanBeWrittenAndReadBack) {
    const uint64_t available = MeminfoKiB("MemAvailable") * 1024;
    ASSERT_GT(available, 0u);
    const size_t page = static_cast<size_t>(sysconf(_SC_PAGESIZE));
    const size_t chunk = 4u << 20;
    const size_t chunks = std::max<size_t>(1, std::min<uint64_t>(available / 4, 256u << 20) / chunk);
    std::vector<uint64_t*> mapped;
    for (size_t c = 0; c < chunks; ++c) {
        void* p = mmap(nullptr, chunk, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        ASSERT_NE(MAP_FAILED, p) << "chunk " << c;
        mapped.push_back(static_cast<uint64_t*>(p));
        for (size_t off = 0; off < chunk; off += page) {
            uint64_t* word = static_cast<uint64_t*>(p) + off / sizeof(uint64_t);
            EXPECT_EQ(0u, word[0]) << "fresh page is not zero";
            word[0] = (static_cast<uint64_t>(c) << 32) | off;
            word[page / sizeof(uint64_t) - 1] = ~word[0];
        }
    }
    size_t bad = 0;
    for (size_t c = 0; c < mapped.size(); ++c) {
        for (size_t off = 0; off < chunk; off += page) {
            const uint64_t* word = mapped[c] + off / sizeof(uint64_t);
            const uint64_t expected = (static_cast<uint64_t>(c) << 32) | off;
            if (word[0] != expected || word[page / sizeof(uint64_t) - 1] != ~expected) {
                ++bad;
            }
        }
        munmap(mapped[c], chunk);
    }
    EXPECT_EQ(0u, bad);
}

}  // namespace

int main(int argc, char** argv) {
    ::testing::InitGoogleTest(&argc, argv);
    return RUN_ALL_TESTS();
}
